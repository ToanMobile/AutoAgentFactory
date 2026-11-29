//! Zero-dependency authenticated local/LAN Web & Mobile Cockpit (HTTP + SSE + QR).
//!
//! Security invariants:
//! - Non-loopback binds without an explicit bearer token (>= 16 chars) are
//!   refused (`UiError::InsecureLanBind`).
//! - Bearer tokens are compared in constant time (`constant_time_eq`).
//! - Query-string tokens (`?token=`) are accepted ONLY on `GET /api/events`
//!   (where browser `EventSource` cannot send custom headers) and NEVER on
//!   mutating `POST` endpoints or JSON API routes.
//! - Foreign `Host` headers on loopback binds (DNS rebinding) and cross-origin
//!   `Origin` headers (CSRF) are rejected with HTTP 403.
//! - Strict security response headers (`X-Content-Type-Options`,
//!   `X-Frame-Options`, `Referrer-Policy`, `Cache-Control`, and HTML CSP) are
//!   attached to every response.

mod dispatch;
mod http_io;
pub mod public_url;
pub mod pwa;
#[cfg(test)]
mod pwa_tests;
pub mod qr;
mod routes;
mod security;
pub mod server;
mod sse;
#[cfg(test)]
mod studio_tests;
#[cfg(test)]
mod tests;

pub(crate) use http_io::{
    backend_error_status, parse_query, percent_decode, with_meta_policy, wrap_ok,
    write_backend_result, write_http_response, write_json_error, write_json_response,
    write_sse_event,
};

use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub use public_url::{TrustedOrigin, parse_trusted_origin, render_remote_pairing_card};
pub use qr::{pairing_url, render_pairing_card, render_qr_ascii};
use security::parse_authority;
pub use security::{
    constant_time_eq, is_loopback_host, validate_ui_config, verify_request_security,
};
pub use server::{UiServerHandle, start_server};

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 4317;
pub const MIN_LAN_TOKEN_LEN: usize = 16;
pub const APPROVE_DISABLED_MSG: &str = "POST /api/approve is disabled by default; start `aaf ui --allow-approve` or use interactive `aaf approve` on a TTY";

pub const HTML_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; \
    style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; \
    frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'";

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Runtime configuration for the local/LAN Web & Mobile Cockpit server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiConfig {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub allow_mutating: bool,
    pub allow_approve: bool,
    pub lan_mode: bool,
    /// Optional validated HTTPS reverse-proxy origin (e.g. Tailscale Serve).
    pub trusted_origin: Option<TrustedOrigin>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_string(),
            port: DEFAULT_PORT,
            token: generate_token(),
            allow_mutating: true,
            allow_approve: false,
            lan_mode: false,
            trusted_origin: None,
        }
    }
}

impl UiConfig {
    /// Builds and validates a [`UiConfig`], auto-generating a 32-hex bearer
    /// token only when binding to a loopback host without an explicit key.
    /// `allow_approve` defaults to `false`; call [`Self::with_allow_approve`] to opt in.
    pub fn resolve(
        host: impl Into<String>,
        port: u16,
        explicit_token: Option<String>,
        allow_mutating: bool,
    ) -> Result<Self, UiError> {
        let host = host.into().trim().to_string();
        let loopback = is_loopback_host(&host);
        let token = match explicit_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
        {
            Some(t) => t,
            None if loopback => generate_token(),
            None => String::new(),
        };
        let cfg = Self {
            host,
            port,
            token,
            allow_mutating,
            allow_approve: false,
            lan_mode: !loopback,
            trusted_origin: None,
        };
        validate_ui_config(&cfg)?;
        Ok(cfg)
    }

    /// Configures a trusted HTTPS reverse-proxy origin (e.g. Tailscale Serve).
    pub fn with_trusted_origin(mut self, origin: Option<TrustedOrigin>) -> Self {
        self.trusted_origin = origin;
        self
    }

    /// Opts in to `POST /api/approve`; fail-closed (`false`) when `allow_mutating` is `false`.
    pub fn with_allow_approve(mut self, allow: bool) -> Self {
        self.allow_approve = allow && self.allow_mutating;
        self
    }

    /// Effective `POST /api/approve` policy (always `false` in read-only mode).
    pub fn effective_allow_approve(&self) -> bool {
        self.allow_mutating && self.allow_approve
    }
}

/// Errors produced when validating configuration or starting the Web UI server.
#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error(
        "refusing non-loopback bind on '{host}' without an explicit bearer token (>= {min_len} chars); set AAF_UI_TOKEN (or pass --key)"
    )]
    InsecureLanBind { host: String, min_len: usize },
    #[error("invalid bind host '{host}'")]
    InvalidHost { host: String },
    #[error("bearer token is empty or contains invalid characters")]
    InvalidToken,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Reason a request was rejected by [`verify_request_security`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecurityRejection {
    Unauthorized(String),
    Forbidden(String),
}

/// Request metadata inspected by [`verify_request_security`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestSecurityContext<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub host_header: Option<&'a str>,
    pub origin_header: Option<&'a str>,
    pub auth_header: Option<&'a str>,
    pub query_token: Option<&'a str>,
    pub require_auth: bool,
    pub allow_query_token: bool,
    pub is_mutating: bool,
}

/// Backend contract implemented by the CLI layer (or test fakes) for the Web UI.
pub trait UiBackend: Send + Sync {
    fn status_json(&self) -> Result<Value, String>;
    fn board_json(&self, state: Option<&str>) -> Result<Value, String>;
    fn task_detail_json(&self, task_id: &str) -> Result<Value, String>;
    fn handover_json(&self, task_id: &str) -> Result<Value, String>;
    fn approve_preview_json(&self, task_id: &str) -> Result<Value, String>;
    fn approve_commit(
        &self,
        task_id: &str,
        expected_lock_fp: &str,
        reviewer: &str,
    ) -> Result<Value, String>;
    fn mutate_task(&self, action: &str, task_id: &str, note: &str) -> Result<Value, String>;
    fn stream_tail_lines(&self, run_id: &str, max_lines: usize) -> Result<Vec<String>, String>;
    fn meta_json(&self) -> Result<Value, String>;
    /// `aaf report` data for the last `since_hours` (all history when `None`).
    fn report_json(&self, _since_hours: Option<u64>) -> Result<Value, String> {
        Err("not found: report is not available in this backend".into())
    }
    /// `aaf report` optionally filtered to a single validated `repo_root`.
    fn report_json_scoped(
        &self,
        since_hours: Option<u64>,
        repo: Option<&str>,
    ) -> Result<Value, String> {
        if repo.is_some() {
            return Err("invalid: repo filter is not supported by this backend".into());
        }
        self.report_json(since_hours)
    }
    /// `aaf doctor` checks of this machine and repository.
    fn doctor_json(&self) -> Result<Value, String> {
        Err("not found: doctor is not available in this backend".into())
    }
    /// `aaf doctor` optionally scoped to a validated `repo_root`.
    fn doctor_json_scoped(&self, repo: Option<&str>) -> Result<Value, String> {
        if repo.is_some() {
            return Err("invalid: repo filter is not supported by this backend".into());
        }
        self.doctor_json()
    }
    /// Worktree git diff for a task.
    fn task_diff_json(&self, _task_id: &str) -> Result<Value, String> {
        Err("not found: diff is not available in this backend".into())
    }
    /// Recorded device proof metadata and image URLs for a task.
    fn task_proof_json(&self, _task_id: &str) -> Result<Value, String> {
        Err("not found: proof is not available in this backend".into())
    }
    /// Raw PNG bytes for a recorded proof image index.
    fn task_proof_image(&self, _task_id: &str, _idx: usize) -> Result<Vec<u8>, String> {
        Err("not found: proof image is not available in this backend".into())
    }
    /// Create a new task in a repository (`POST /api/tasks`).
    fn create_task_json(&self, _body: &Value) -> Result<Value, String> {
        Err("refused: task creation is not available in this backend".into())
    }
    /// Full accounts panel data (AAF pool + optional CC Switcher quota/assignments).
    fn accounts_json(&self, _refresh: bool) -> Result<Value, String> {
        Err("not found: accounts panel is not available in this backend".into())
    }
    /// Task execution pipeline DAG (read-only from DB events and runs).
    fn task_pipeline_json(&self, _task_id: &str) -> Result<Value, String> {
        Err("not found: pipeline is not available in this backend".into())
    }
    /// Read-only list of SOP run checkpoints under `<data_dir>/sops/*.json`.
    fn sop_runs_json(&self) -> Result<Value, String> {
        Ok(serde_json::json!({ "runs": [] }))
    }
    /// Mutates a task with optional structured inline diff review comments.
    fn mutate_task_with_comments(
        &self,
        action: &str,
        task_id: &str,
        note: &str,
        _comments: &[Value],
    ) -> Result<Value, String> {
        self.mutate_task(action, task_id, note)
    }
    /// Lists per-repo structured memories (read-only).
    fn memories_json(
        &self,
        _repo: Option<&str>,
        _category: Option<&str>,
        _status: Option<&str>,
    ) -> Result<Value, String> {
        Err("not found: memories API is not available in this backend".into())
    }
    /// Creates or upserts an operator memory row (`POST /api/memories`).
    fn create_memory_json(&self, _body: &Value) -> Result<Value, String> {
        Err("refused: memory mutations are not available in this backend".into())
    }
    /// Updates an existing memory row by id (`POST /api/memories/:id`).
    fn update_memory_json(&self, _id: i64, _body: &Value) -> Result<Value, String> {
        Err("refused: memory mutations are not available in this backend".into())
    }
    /// Deletes a single memory row by id (`DELETE /api/memories/:id`).
    fn delete_memory_json(&self, _id: i64, _repo: Option<&str>) -> Result<Value, String> {
        Err("refused: memory mutations are not available in this backend".into())
    }
    /// Dry-run preview of stale memory pruning (`GET /api/memories/prune`).
    fn prune_memories_preview_json(
        &self,
        _repo: Option<&str>,
        _below: Option<u8>,
        _expired_only: bool,
    ) -> Result<Value, String> {
        Err("not found: memory prune preview is not available in this backend".into())
    }
    /// Applies stale memory pruning (`POST /api/memories/prune`).
    fn prune_memories_apply_json(&self, _body: &Value) -> Result<Value, String> {
        Err("refused: memory pruning is not available in this backend".into())
    }
    /// Lists discovered symlink-safe repo skills (`GET /api/skills`).
    fn skills_json(&self, _repo: Option<&str>) -> Result<Value, String> {
        Err("not found: skills API is not available in this backend".into())
    }
    /// Previews progressive skill matching (`POST /api/skills/match`, read-only).
    fn skills_match_json(&self, _body: &Value) -> Result<Value, String> {
        Err("not found: skills match API is not available in this backend".into())
    }
    /// Observational per-repo memory effectiveness summary (`GET /api/knowledge/summary`).
    fn knowledge_summary_json(
        &self,
        _repo: Option<&str>,
        _since_hours: Option<u64>,
    ) -> Result<Value, String> {
        Err("not found: knowledge summary is not available in this backend".into())
    }
}

/// Generates a 32-character lowercase hex bearer token (128 bits of entropy).
pub fn generate_token() -> String {
    let mut entropy = [0u8; 32];
    if let Ok(mut f) = File::open("/dev/urandom") {
        let _ = f.read_exact(&mut entropy);
    }
    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let r1 = RandomState::new().build_hasher().finish();
    let r2 = RandomState::new().build_hasher().finish();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());

    let mut hasher = Sha256::new();
    hasher.update(entropy);
    hasher.update(r1.to_le_bytes());
    hasher.update(r2.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();

    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
