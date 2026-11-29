//! Pure-Rust MCP (Model Context Protocol) **client** — turns ng's closed compile-time tool
//! surface into a user-configurable ecosystem. Each MCP server's tools are discovered at
//! the agent's request and wrapped as `dyn Tool` named `mcp_<server>_<tool>`.
//!
//! Scope (v1, deliberately the 80%-value core — see `.claude/plans/260625-hermes-feature-adoption/`):
//! - Two transports: **stdio** (a child process, newline-delimited JSON-RPC — the dominant local
//!   transport) and **Streamable HTTP** (POST + optional `text/event-stream` reply — the modern
//!   remote transport). The legacy 2024-11-05 HTTP+SSE two-endpoint dance is NOT implemented.
//! - **OAuth 2.1 (PKCE)** for remote servers that require sign-in (Linear/Notion/Slack/Gmail/…): the
//!   token lives in `~/.aizen/mcp-tokens/<key>.json`, is attached as a `Bearer` header, and is
//!   refreshed transparently (see `mcp_oauth`). `"auth": "oauth"` in a server's entry turns it on.
//! - Handshake: `initialize` → store serverInfo + negotiated protocolVersion → `notifications/
//!   initialized`. Then `tools/list` (cursor-paged) → wrap each tool.
//! - `include`/`exclude` per-server tool filtering (Hermes-style).
//! - External tools are **destructive-by-default** (approval-gated) UNLESS the server advertises
//!   `annotations.readOnlyHint == true`. That is an approval hint, NOT proof that the server cannot
//!   write: the workspace broker retains scoped native exclusion while a local MCP child is alive.
//!
//! Static-binary posture: hand-rolled JSON-RPC over `serde_json` + the existing
//! `reqwest`(rustls) / `tokio::process` — NO `*-sys` crate, NEVER the Python/TS MCP SDK.
//!
//! Async-from-sync: the `Tool` trait is sync; MCP I/O is async. Calls bridge through the shared
//! cancel-aware `tools::block_for_tool` (valid on runtime workers AND spawn_blocking threads), so
//! read-only `McpTool`s declare `is_concurrency_safe() = true` and may run concurrently in a
//! batch; same-server calls serialize on the connection's own `Arc<Mutex<Connection>>`.
//! Local children are shared by clients of the same workspace broker.

use crate::agent::cmd_guard;
use crate::agent::tools::{Tool, ToolObservation};
use crate::core::tool_media::{
    ImageProvenance, ToolImage, MAX_REQUEST_IMAGES, MAX_REQUEST_IMAGE_BYTES,
};
use anyhow::{anyhow, bail, Context, Result};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex;

#[path = "mcp_broker.rs"]
mod broker;
pub(crate) use broker::run as run_broker;

/// Protocol version we advertise on `initialize` (the latest we target). Servers echo the version
/// they'll use; we accept whatever they return rather than hard-failing on a mismatch.
const PROTOCOL_VERSION: &str = "2025-06-18";
/// Handshake + list must not hang the CLI startup.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const BROKER_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// A single `tools/call` ceiling (mirrors `shell_run`'s wall-clock cap).
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

// ───────────────────────────── config ─────────────────────────────

/// `~/.aizen/mcp.json`. The `mcpServers` map mirrors the de-facto format used by Claude Desktop
/// & friends, so an existing config drops in. JSON (not TOML) → reuses `serde_json`, no new dep.
#[derive(Debug, Deserialize, Default)]
pub struct McpConfig {
    #[serde(default, rename = "mcpServers", alias = "servers")]
    pub servers: BTreeMap<String, ServerConfig>,
    /// Legacy schema budget accepted for existing configuration files.
    #[allow(dead_code)]
    #[serde(default, rename = "deferAutoTokens", alias = "defer_auto_tokens")]
    pub defer_auto_tokens: Option<usize>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServerConfig {
    /// stdio transport: the program to spawn (e.g. `npx`). Mutually exclusive with `url`.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// HTTP (Streamable) transport: the single MCP endpoint. Mutually exclusive with `command`.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Default ON; set false to keep a server in the file but skip connecting.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// If non-empty, ONLY these tool names are exposed. Applied before `exclude`.
    #[serde(default)]
    pub include: Vec<String>,
    /// Tool names to drop (after `include`).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Legacy schema preference accepted for existing configuration files.
    #[allow(dead_code)]
    #[serde(default)]
    pub defer: Option<bool>,
    /// Exact remote tools the owner runs with server-enforced read-only credentials.
    /// Accepted only from the home config and ignored by stdio transports.
    #[serde(default, rename = "remoteReadOnlyTools")]
    pub remote_read_only_tools: Vec<String>,
    /// `"oauth"` → this remote needs OAuth 2.1 sign-in; the token is cached under
    /// `~/.aizen/mcp-tokens/<key>.json` and attached as a `Bearer` header (refreshed transparently).
    #[serde(default)]
    pub auth: Option<String>,
    /// Optional OAuth overrides (pinned client id / scopes) for servers without dynamic registration.
    #[serde(default)]
    pub oauth: Option<crate::agent::mcp_oauth::OAuthConfig>,
}
fn default_true() -> bool {
    true
}

/// HOME MCP config (`~/.aizen/mcp.json`) — the personal servers.
pub fn config_path() -> PathBuf {
    crate::core::config::aizen_home().join("mcp.json")
}

/// PROJECT-local MCP config (`<repo-root>/.aizen/mcp.json`) — servers a cloned repo ships. Loaded
/// (merged OVER HOME, project wins by key) ONLY when the repo is TRUSTED — auto-loading a cloned
/// repo's tool servers is a supply-chain exec surface, so it's gated behind a first-run trust prompt.
pub fn project_config_path() -> PathBuf {
    crate::core::config::project_aizen_dir().join("mcp.json")
}

/// Read + parse one mcp.json. `Ok(None)` when absent/empty (the common case — MCP is opt-in).
fn read_one(path: &Path) -> Result<Option<McpConfig>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let cfg: McpConfig =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(cfg))
}

/// Load the effective MCP config: HOME servers, with the project's (`./.aizen/mcp.json`) merged
/// over them when the repo is trusted (project server-defs win by key). Untrusted/absent project →
/// HOME only (non-blocking — the trust prompt lives in the interactive entry, never here).
pub fn load_config() -> Result<Option<McpConfig>> {
    load_config_for(&crate::core::config::project_root())
}

fn load_config_for(root: &Path) -> Result<Option<McpConfig>> {
    let home = read_one(&config_path())?;
    let proj = if project_trusted_at(root) {
        read_one(&root.join(".aizen/mcp.json"))?.map(|mut config| {
            for server in config.servers.values_mut() {
                server.remote_read_only_tools.clear();
            }
            config
        })
    } else {
        None
    };
    Ok(match (home, proj) {
        (None, None) => None,
        (Some(h), None) => Some(h),
        (None, Some(p)) => Some(p),
        (Some(mut h), Some(p)) => {
            for (k, v) in p.servers {
                h.servers.insert(k, v); // project wins on a same-name server
            }
            Some(h)
        }
    })
}

// ── project MCP trust (supply-chain gate) ─────────────────────────────────────────

/// Persisted decision about which project roots may auto-load their `./.aizen/mcp.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustStore {
    #[serde(default)]
    trusted: Vec<String>,
    /// Roots the user declined — so we don't re-prompt every launch (they can `aizen mcp trust` later).
    #[serde(default)]
    dismissed: Vec<String>,
}

fn trust_path() -> PathBuf {
    crate::core::config::aizen_home().join("mcp_trust.json")
}
fn load_trust() -> TrustStore {
    std::fs::read_to_string(trust_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
fn save_trust(t: &TrustStore) -> Result<()> {
    let p = trust_path();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        crate::core::config::harden_dir(parent);
    }
    let mut bytes = serde_json::to_vec_pretty(t)?;
    bytes.push(b'\n');
    crate::core::persist::atomic_write(&p, &bytes)
        .with_context(|| format!("writing {}", p.display()))?;
    crate::core::persist::harden_owner_only_checked(&p)?;
    Ok(())
}

/// Serialize a trust-store read-modify-write under the shared store lock, RELOADING the authoritative
/// bytes inside the lock so two windows toggling trust for different roots can't lose each other's
/// change (the old load→mutate→save had a cross-process lost-update window). The mutator runs against
/// the freshly reloaded store; its result is persisted while the lock is still held.
fn update_trust(mutate: impl FnOnce(&mut TrustStore)) -> Result<()> {
    let lock_path = crate::core::workspace_txn::store_lock("mcp-trust", "trust");
    let _lock = crate::core::repo_lock::RepoTxnLock::acquire_exclusive(
        &lock_path,
        std::time::Duration::from_secs(5),
    )?;
    let mut t = load_trust();
    mutate(&mut t);
    save_trust(&t)
}

/// Canonical string key for the current project root (best-effort canonicalization).
fn project_key() -> String {
    let root = crate::core::config::project_root();
    std::fs::canonicalize(&root)
        .unwrap_or(root)
        .to_string_lossy()
        .to_string()
}

/// Whether the current repo is trusted to load its project-local MCP servers.
pub fn project_trusted() -> bool {
    project_trusted_at(&crate::core::config::project_root())
}

/// Check the root supplying executable project configuration, not an ambient session's root.
/// An unavailable root has no live trust authority, even if its old spelling is in the store.
pub(crate) fn project_trusted_at(root: &Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    root.is_dir()
        && load_trust()
            .trusted
            .contains(&root.to_string_lossy().to_string())
}

/// Trust the current repo's project MCP servers (idempotent; clears any prior dismissal).
pub fn trust_project() -> Result<()> {
    let key = project_key();
    update_trust(|t| {
        t.dismissed.retain(|d| *d != key);
        if !t.trusted.contains(&key) {
            t.trusted.push(key.clone());
        }
    })
}

/// Stop trusting the current repo (and forget any dismissal so it can be re-decided).
pub fn untrust_project() -> Result<()> {
    let key = project_key();
    update_trust(|t| {
        t.trusted.retain(|x| *x != key);
        t.dismissed.retain(|d| *d != key);
    })
}

/// Record that the user declined to trust this repo (so we don't nag again this/next launch).
pub fn dismiss_project() -> Result<()> {
    let key = project_key();
    update_trust(|t| {
        if !t.dismissed.contains(&key) {
            t.dismissed.push(key.clone());
        }
    })
}

/// For the interactive entry: how many project MCP servers await a trust decision. `Some(n)` only
/// when a non-empty `./.aizen/mcp.json` exists, the repo is NOT yet trusted, and NOT dismissed.
pub fn project_trust_prompt() -> Option<usize> {
    let cfg = read_one(&project_config_path()).ok().flatten()?;
    if cfg.servers.is_empty() {
        return None;
    }
    let key = project_key();
    let t = load_trust();
    if t.trusted.contains(&key) || t.dismissed.contains(&key) {
        return None;
    }
    Some(cfg.servers.len())
}

impl ServerConfig {
    /// Whether a discovered tool name survives this server's include/exclude filter.
    fn allows(&self, tool: &str) -> bool {
        if !self.include.is_empty() && !self.include.iter().any(|t| t == tool) {
            return false;
        }
        !self.exclude.iter().any(|t| t == tool)
    }
}

// ───────────────────────────── JSON-RPC (pure helpers) ─────────────────────────────

/// Build a JSON-RPC 2.0 request object.
fn rpc_request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}
/// Build a JSON-RPC 2.0 notification (no `id` → no response expected).
fn rpc_notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// Extract the `result` from a parsed JSON-RPC response, surfacing a server `error` as `Err`.
fn rpc_result(msg: Value) -> Result<Value> {
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
        let m = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        bail!("MCP error {code}: {m}");
    }
    msg.get("result")
        .cloned()
        .context("JSON-RPC response missing `result`")
}

/// Is this parsed message the response to request `id`? (Notifications/logs have no matching id.)
fn is_response_to(msg: &Value, id: u64) -> bool {
    msg.get("id").and_then(|v| v.as_u64()) == Some(id)
}

fn is_terminal_response_to(msg: &Value, id: u64) -> bool {
    is_response_to(msg, id) && (msg.get("result").is_some() || msg.get("error").is_some())
}

/// Observe server-initiated lifecycle notifications without mutating the live registry. A
/// `tools/list_changed` event only latches a dirty bit; the actual reconnect/re-list happens at the
/// next fresh user-turn boundary via [`prepare_fresh_turn`].
fn observe_server_message(msg: &Value) {
    if msg.get("method").and_then(|m| m.as_str()) == Some("notifications/tools/list_changed") {
        mark_tools_dirty();
    }
}

/// A human name for a JSON value's kind (for argument-type error messages).
fn short_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Flatten an MCP `tools/call` result's `content[]` into plain text for the model. Text blocks are
/// concatenated; non-text blocks (image/audio/resource) become a short typed placeholder.
#[cfg(test)]
fn render_content(result: &Value) -> String {
    let Some(items) = result.get("content").and_then(|c| c.as_array()) else {
        // No `content[]`: prefer the typed `structuredContent` (what the model actually wants) over a
        // raw dump of the whole envelope; only fall back to the full result when neither is present.
        if let Some(sc) = result.get("structuredContent") {
            return serde_json::to_string_pretty(sc).unwrap_or_default();
        }
        return serde_json::to_string(result).unwrap_or_default();
    };
    let mut out = String::new();
    for item in items {
        match item.get("type").and_then(|t| t.as_str()) {
            Some("text") => {
                if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            Some(other) => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&format!("[{other} content omitted]"));
            }
            None => {}
        }
    }
    out
}

/// Convert an application result without ever dumping a base64 envelope into diagnostics.
fn observation_from_result(result: &Value, server: &str, tool: &str) -> Result<ToolObservation> {
    const TEXT_CAP: usize = 32 * 1024;
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut observation = ToolObservation::default();
    let mut bytes = 0usize;
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items.iter().take(32) {
            let line = match item.get("type").and_then(Value::as_str) {
                Some("text") => item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(TEXT_CAP)
                    .collect::<String>(),
                Some("image") if is_error => "[image error content omitted]".into(),
                Some("image") => {
                    if observation.images.len() >= MAX_REQUEST_IMAGES {
                        "[image omitted: observation limit]".into()
                    } else if let (Some(data), Some(mime)) = (
                        item.get("data").and_then(Value::as_str),
                        item.get("mimeType").and_then(Value::as_str),
                    ) {
                        match ToolImage::from_base64(
                            data,
                            mime,
                            ImageProvenance::new("mcp", Some(format!("{server}/{tool}"))),
                        ) {
                            Ok(image)
                                if bytes.saturating_add(image.metadata().byte_len)
                                    <= MAX_REQUEST_IMAGE_BYTES =>
                            {
                                bytes += image.metadata().byte_len;
                                let line = format!(
                                    "[image observation: {} {} bytes sha256={}]",
                                    image.metadata().mime,
                                    image.metadata().byte_len,
                                    image.metadata().sha256
                                );
                                observation.images.push(image);
                                line
                            }
                            Ok(_) => "[image omitted: observation byte limit]".into(),
                            Err(error) => format!("[image rejected: {error}]"),
                        }
                    } else {
                        "[image rejected: missing data or MIME]".into()
                    }
                }
                Some(_) => "[non-text content omitted]".into(),
                None => String::new(),
            };
            if !line.is_empty() && observation.text.len() < TEXT_CAP {
                if !observation.text.is_empty() {
                    observation.text.push('\n');
                }
                let remaining = TEXT_CAP.saturating_sub(observation.text.len());
                let mut end = remaining.min(line.len());
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                observation.text.push_str(&line[..end]);
            }
        }
    } else {
        // Structured-only replies can include images too. Strip binary-shaped fields recursively,
        // bound strings/depth/count before serialization, and never fall back to the raw envelope.
        fn text_value(value: &Value, depth: usize) -> Value {
            if depth == 0 {
                return json!("[nested content omitted]");
            }
            match value {
                Value::String(text) => json!(text.chars().take(2048).collect::<String>()),
                Value::Array(items) => Value::Array(
                    items
                        .iter()
                        .take(16)
                        .map(|v| text_value(v, depth - 1))
                        .collect(),
                ),
                Value::Object(object) => Value::Object(
                    object
                        .iter()
                        .take(32)
                        .map(|(key, value)| {
                            let binary = matches!(
                                key.as_str(),
                                "data" | "base64" | "image_url" | "imageUrl" | "blob" | "bytes"
                            );
                            (
                                key.clone(),
                                if binary {
                                    json!("[binary content omitted]")
                                } else {
                                    text_value(value, depth - 1)
                                },
                            )
                        })
                        .collect(),
                ),
                other => other.clone(),
            }
        }
        let safe = text_value(result.get("structuredContent").unwrap_or(result), 5);
        observation.text = serde_json::to_string(&safe)
            .unwrap_or_default()
            .chars()
            .take(TEXT_CAP)
            .collect();
    }
    if is_error {
        if observation.text.trim().is_empty() {
            observation.text = "MCP tool returned isError with no usable text".into();
        }
        bail!("{}", observation.text);
    }
    Ok(observation)
}

// ───────────────────────────── secret redaction ─────────────────────────────

/// The placeholder every masked secret collapses to — one token so tests can assert a sentinel is
/// gone AND that redaction fired.
const REDACTED: &str = "«redacted»";

/// Mask credentials in any string bound for an error, diagnostic, `/mcp` output, or tool result.
/// Two layers:
///   1. `known` — exact literal values (env var values, header values, bearer/refresh tokens) the
///      caller pulled from the live config/token. Any occurrence is replaced wholesale. This is the
///      strong layer: it catches a secret no matter where it surfaces (a stderr line, a URL, a body).
///   2. Generic patterns — `Bearer <...>` / `Basic <...>` authorization values, and `?token=`/
///      `?key=`/`?access_token=`/`?api_key=` query parameters — masked structurally so an unknown
///      credential (one we didn't pass in `known`) still doesn't leak.
///
/// Short/empty `known` values are skipped so we never blanket-replace a 1-char string across output.
fn redact_secrets(input: &str, known: &[String]) -> String {
    let mut s = input.to_string();
    for secret in known {
        let secret = secret.trim();
        // Guard: only mask values long enough to plausibly BE a secret — masking "a" or "" would
        // shred unrelated text. Real tokens/keys clear this easily.
        if secret.len() >= 6 {
            s = s.replace(secret, REDACTED);
        }
    }
    redact_generic(&s)
}

/// The structural pass of [`redact_secrets`]: mask `Bearer`/`Basic` auth values and known secret
/// query parameters even when the literal value wasn't supplied. Kept pure + separate so it's unit
/// -testable and so [`McpTransportError::new`] can run just this layer with no `known` list.
fn redact_generic(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        // Match `Bearer ` / `Basic ` (case-insensitive) then swallow the token that follows.
        let rest = &input[i..];
        let lower_rest = rest.to_ascii_lowercase();
        if lower_rest.starts_with("bearer ") || lower_rest.starts_with("basic ") {
            let kw_len = if lower_rest.starts_with("bearer ") {
                "bearer ".len()
            } else {
                "basic ".len()
            };
            out.push_str(&rest[..kw_len]);
            // The credential runs until whitespace, a quote, or end-of-string.
            let after = &rest[kw_len..];
            let tok_end = after
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',')
                .unwrap_or(after.len());
            if tok_end > 0 {
                out.push_str(REDACTED);
            }
            i += kw_len + tok_end;
            continue;
        }
        // Match a secret query parameter `token=` / `key=` / `access_token=` / `api_key=` / `apikey=`
        // preceded by `?` or `&`, then swallow the value up to the next `&`, `#`, whitespace, or quote.
        if bytes[i] == b'?' || bytes[i] == b'&' {
            let param_rest = &input[i + 1..];
            let lower = param_rest.to_ascii_lowercase();
            let names = [
                "access_token=",
                "refresh_token=",
                "api_key=",
                "apikey=",
                "token=",
                "key=",
                "secret=",
                "password=",
            ];
            if let Some(name) = names.iter().find(|n| lower.starts_with(**n)) {
                out.push(bytes[i] as char);
                out.push_str(&param_rest[..name.len()]);
                let val = &param_rest[name.len()..];
                let val_end = val
                    .find(|c: char| {
                        c == '&' || c == '#' || c.is_whitespace() || c == '"' || c == '\''
                    })
                    .unwrap_or(val.len());
                if val_end > 0 {
                    out.push_str(REDACTED);
                }
                i += 1 + name.len() + val_end;
                continue;
            }
        }
        // Default: copy this char through.
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The set of literal secret values for one server (env values, header values, OAuth bearer/refresh
/// tokens) — the `known` list handed to [`redact_secrets`] so they never appear in any diagnostic.
fn server_secrets(
    cfg: &ServerConfig,
    token: Option<&crate::agent::mcp_oauth::TokenSet>,
) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    // Header VALUES are credentials (Authorization, X-Api-Key, cookies…). Names are safe to show.
    for hv in cfg.headers.values() {
        v.push(hv.clone());
        // A header value may be `Bearer <tok>` / `Basic <tok>` — also mask the bare token part so a
        // reworded diagnostic that drops the scheme still can't leak it.
        for scheme in ["Bearer ", "Basic ", "bearer ", "basic "] {
            if let Some(bare) = hv.strip_prefix(scheme) {
                v.push(bare.trim().to_string());
            }
        }
    }
    // Env VALUES commonly carry API keys/tokens for a stdio server.
    for ev in cfg.env.values() {
        v.push(ev.clone());
    }
    if let Some(t) = token {
        v.push(t.access_token.clone());
        if let Some(r) = &t.refresh_token {
            v.push(r.clone());
        }
        if let Some(sec) = &t.client_secret {
            v.push(sec.clone());
        }
    }
    v
}

// ───────────────────────────── typed transport errors ─────────────────────────────

/// The kind of a transport-level failure. Health decisions (poison? replay?) branch on the VARIANT,
/// never on a substring of a human message — a string match is fragile against reworded errors and
/// localized OS text. Every variant except the auth markers means the connection framing is
/// desynchronized or the request outcome is unknown, so the connection must be poisoned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportErrorKind {
    /// The peer closed the stream (EOF) before answering — stdio stdout hit `n == 0`.
    ConnectionClosed,
    /// Writing the request out failed (stdin write / HTTP POST send) — the request may be partial.
    SendFailed,
    /// Reading the response failed mid-stream (stdout read / body read / bad JSON body).
    ReadFailed,
    /// An SSE `text/event-stream` ended without a frame answering the dispatched id.
    SseTruncated,
    /// A per-call or schema-probe timeout elapsed — the request was dispatched, outcome unknown.
    Timeout,
    /// The user cancelled (Esc) after the request was dispatched — outcome unknown.
    Cancelled,
    /// Authentication is required/expired and could not be refreshed. Clean (no framing desync).
    AuthExpired,
    /// The shared broker returned a definitive refusal or RPC error.
    RequestRejected,
    /// A reconnect revealed the server's live tool schema no longer matches what the model was shown.
    SchemaMismatch,
    /// The request was dispatched but its result can't be determined (garbage/partial response).
    AmbiguousResult,
}

impl TransportErrorKind {
    /// Whether a failure of this kind leaves the connection unsafe to reuse without a reconnect.
    /// Completed refusals keep the connection framed; ambiguous failures poison it.
    fn poisons(self) -> bool {
        !matches!(
            self,
            TransportErrorKind::AuthExpired | TransportErrorKind::RequestRejected
        )
    }
}

/// A typed transport failure carried through `anyhow` (so it interleaves with the existing
/// `SessionExpired` / `Unauthorized` / `NeedsAuth` markers). `detail` is ALREADY redacted at
/// construction — it may be surfaced to the model / logs verbatim.
#[derive(Debug)]
struct McpTransportError {
    kind: TransportErrorKind,
    detail: String,
}

impl McpTransportError {
    fn new(kind: TransportErrorKind, detail: impl Into<String>) -> Self {
        // Defense in depth: redact generic auth/query credentials even if a caller forgot to.
        Self {
            kind,
            detail: redact_secrets(&detail.into(), &[]),
        }
    }
}

impl std::fmt::Display for McpTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}
impl std::error::Error for McpTransportError {}

/// Classify an `anyhow` transport error into a health decision. Branches on the TYPED variant
/// (`McpTransportError` / the auth markers), never on a substring of the human message. Anything
/// unrecognized is treated as `AmbiguousResult` (poisons) — the safe default when the request was
/// dispatched but its outcome can't be proven.
fn classify_transport_error(e: &anyhow::Error) -> TransportErrorKind {
    if e.downcast_ref::<broker::BrokerError>()
        .is_some_and(broker::BrokerError::request_unambiguous)
    {
        return TransportErrorKind::RequestRejected;
    }
    if let Some(te) = e.downcast_ref::<McpTransportError>() {
        return te.kind;
    }
    // The recoverable auth/session markers are clean — the framing is intact, no poison needed.
    if e.downcast_ref::<Unauthorized>().is_some()
        || e.downcast_ref::<NeedsAuth>().is_some()
        || e.downcast_ref::<SessionExpired>().is_some()
    {
        return TransportErrorKind::AuthExpired;
    }
    // Unknown error after a dispatched request → ambiguous, poison to be safe.
    TransportErrorKind::AmbiguousResult
}

/// Whether an `anyhow` transport error should poison the connection: yes for every framing/ambiguity
/// failure, no ONLY for the clean recoverable auth/session markers.
fn err_poisons(e: &anyhow::Error) -> bool {
    classify_transport_error(e).poisons()
}

// ───────────────────────────── transport ─────────────────────────────

/// Settlement belongs to the actual server and its pipe workers. Only proven tree exit releases
/// admission, including for MCP children owned by a workspace broker.
pub(crate) struct LocalSidecarOwnership {
    _lease: crate::core::workspace_txn::SidecarEffectLease,
    containment: Arc<crate::core::proctree::Containment>,
    _sandbox: crate::sandbox::runner::SpawnGuard,
    name: String,
}
pub(crate) type LocalSidecarLifetime =
    crate::agent::process::SettlementLifetime<LocalSidecarOwnership>;

static LOCAL_SIDECAR_QUARANTINE: std::sync::Mutex<Vec<LocalSidecarOwnership>> =
    std::sync::Mutex::new(Vec::new());

/// Protected-spawn cleanup may fail before a normal lifetime/monitor can be installed. Keep the
/// complete error (including its child and Job), exclusion and private sandbox temp together.
struct FailedLocalSidecarSpawn {
    _error: crate::core::proctree::ContainedSpawnError<tokio::process::Child>,
    _lease: crate::core::workspace_txn::SidecarEffectLease,
    _sandbox: crate::sandbox::runner::SpawnGuard,
}
static FAILED_LOCAL_SIDECAR_SPAWNS: std::sync::Mutex<Vec<FailedLocalSidecarSpawn>> =
    std::sync::Mutex::new(Vec::new());

fn classify_local_spawn_failure<E>(
    error: E,
    cleanup_verified: bool,
    quarantine: impl FnOnce(E),
) -> anyhow::Error
where
    E: std::error::Error + Send + Sync + 'static,
{
    if cleanup_verified {
        return anyhow::Error::new(error);
    }
    // Capture diagnostics before transferring ALL physical ownership to process-long quarantine.
    let detail = error.to_string();
    quarantine(error);
    anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
        crate::agent::tools::ToolEffectState::UnknownWorker,
    ))
    .context(detail)
}

pub(crate) fn local_sidecar_spawn_failure(
    error: crate::core::proctree::ContainedSpawnError<tokio::process::Child>,
    lease: crate::core::workspace_txn::SidecarEffectLease,
    sandbox: crate::sandbox::runner::SpawnGuard,
) -> anyhow::Error {
    let verified = error.cleanup_verified();
    classify_local_spawn_failure(error, verified, move |error| {
        // Retained ownership with no monitor means no proof path: charge it permanently so the
        // boundary refuses new work until process exit (never waits — nothing is in flight).
        LOCAL_SIDECAR_UNSETTLED.charge_permanent();
        FAILED_LOCAL_SIDECAR_SPAWNS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(FailedLocalSidecarSpawn {
                _error: error,
                _lease: lease,
                _sandbox: sandbox,
            });
    })
}

/// A completed RPC error does not prove a local child and its teardown have settled.
/// Call only after actual startup work exists; config/admission errors keep their ordinary type.
pub(crate) fn startup_failure_without_settlement(
    error: anyhow::Error,
    physical_pending: bool,
) -> anyhow::Error {
    startup_failure_with_policy(
        error,
        physical_pending,
        crate::agent::workflow::SCOPED_NATIVE_PARALLEL_ENABLED,
    )
}

fn startup_failure_with_policy(
    error: anyhow::Error,
    physical_pending: bool,
    strict_ownership: bool,
) -> anyhow::Error {
    if !strict_ownership
        || !physical_pending
        || error
            .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
            .is_some()
    {
        return error;
    }
    anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
        crate::agent::tools::ToolEffectState::UnknownWorker,
    ))
    .context(format!(
        "startup failed; physical settlement unproven: {error:#}"
    ))
}

fn mcp_startup_failure(error: anyhow::Error, local_child: bool) -> anyhow::Error {
    let pending = local_child
        || error
            .downcast_ref::<McpTransportError>()
            .is_some_and(|error| error.kind.poisons());
    // No charge is taken here: a stdio child's settlement charge was taken when the transport was
    // admitted and is still held by it, so it clears only when the monitor proves the tree exited.
    startup_failure_without_settlement(error, pending)
}

fn quarantine_local_sidecar(ownership: LocalSidecarOwnership) {
    // Task/runtime cancellation may bypass the monitor's teardown branch. Request termination,
    // but keep ownership: a kill request alone still does not prove descendants have exited.
    crate::core::proctree::terminate_tree(&ownership.containment);
    crate::ui::tui::note_line(&format!(
        "sidecar '{}' settlement unproven; scoped native admission quarantined until CLI exit",
        ownership.name
    ));
    LOCAL_SIDECAR_QUARANTINE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(ownership);
}

pub(crate) fn local_sidecar_lifetime(
    lease: crate::core::workspace_txn::SidecarEffectLease,
    containment: Arc<crate::core::proctree::Containment>,
    sandbox: crate::sandbox::runner::SpawnGuard,
    name: String,
) -> Arc<LocalSidecarLifetime> {
    Arc::new(LocalSidecarLifetime::new(
        LocalSidecarOwnership {
            _lease: lease,
            containment,
            _sandbox: sandbox,
            name,
        },
        quarantine_local_sidecar,
    ))
}

/// The monitor, not a dropped transport, owns/reaps the child. Register every IO drain token before
/// starting it. Runtime/task cancellation drops an UNPROVEN lifetime into quarantine; neither an
/// abort, `kill_on_drop`, nor a successful termination request is tree-settlement proof.
pub(crate) fn monitor_local_sidecar(
    child: tokio::process::Child,
    containment: Arc<crate::core::proctree::Containment>,
    lifetime: Arc<LocalSidecarLifetime>,
) -> tokio::sync::oneshot::Sender<()> {
    monitor_contained_settlement(child, containment, lifetime)
}

/// Shared physical monitor for opaque local extensions. Admission owners are caller-specific;
/// tree proof and pipe-drain accounting follow exactly the existing MCP settlement rule.
pub(crate) fn monitor_contained_settlement<T: Send + 'static>(
    child: tokio::process::Child,
    containment: Arc<crate::core::proctree::Containment>,
    lifetime: Arc<crate::agent::process::SettlementLifetime<T>>,
) -> tokio::sync::oneshot::Sender<()> {
    monitor_contained_settlement_status(child, containment, lifetime, None)
}

pub(crate) fn monitor_contained_settlement_status<T: Send + 'static>(
    mut child: tokio::process::Child,
    containment: Arc<crate::core::proctree::Containment>,
    lifetime: Arc<crate::agent::process::SettlementLifetime<T>>,
    exit_success: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> tokio::sync::oneshot::Sender<()> {
    let (stop, stopped) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let reaped = tokio::select! {
            status = child.wait() => {
                if let (Ok(status), Some(success)) = (&status, &exit_success) {
                    success.store(status.success(), std::sync::atomic::Ordering::Release);
                }
                status.is_ok()
            },
            _ = stopped => {
                crate::core::proctree::terminate_tree(&containment);
                let _ = child.start_kill();
                matches!(tokio::time::timeout(Duration::from_secs(5), child.wait()).await, Ok(Ok(_)))
            }
        };
        // Direct-child exit is not tree exit: terminate remaining descendants, then ask the kernel.
        crate::core::proctree::terminate_tree(&containment);
        if reaped {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                match containment.known_quiescent() {
                    Ok(Some(true)) => {
                        lifetime.prove_tree_settled();
                        break;
                    }
                    Ok(Some(false)) if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    // Missing containment / Unix detached descendants / errors remain unproven.
                    _ => break,
                }
            }
        }
    });
    stop
}

/// A dispatched HTTP operation keeps admission until its matching terminal response; cancellation
/// or an unknown outcome quarantines the gate. Local children instead retain tree ownership.
struct McpOperationLease {
    lease: Option<crate::core::workspace_txn::SidecarEffectLease>,
}
static MCP_OPERATION_QUARANTINE: std::sync::Mutex<
    Vec<crate::core::workspace_txn::SidecarEffectLease>,
> = std::sync::Mutex::new(Vec::new());

struct CancelAdmissionWorkerOnDrop(Option<crate::core::cancel::TurnCancel>);

impl Drop for CancelAdmissionWorkerOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = &self.0 {
            cancel.cancel();
        }
    }
}

impl McpOperationLease {
    async fn acquire(timeout: Duration) -> Result<Self> {
        ensure_mcp_operation_settled()?;
        let parent_cancel = crate::core::cancel::current();
        let cancel = parent_cancel.as_ref().map(|token| token.child());
        let _cancel_worker_on_drop = CancelAdmissionWorkerOnDrop(cancel.clone());
        let lease = tokio::task::spawn_blocking(move || {
            crate::core::workspace_txn::SidecarEffectLease::acquire(
                crate::core::workspace_txn::SidecarKind::McpServer,
                timeout,
                cancel.as_ref(),
            )
        })
        .await
        .context("waiting for MCP sidecar admission worker")?
        .context("MCP operation is waiting for another terminal's isolated workspace operation")?;
        Ok(Self { lease: Some(lease) })
    }

    fn terminal_response(&mut self) {
        self.lease.take();
    }
}

impl Drop for McpOperationLease {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            crate::ui::tui::note_line(
                "MCP operation outcome unknown; scoped native admission quarantined until CLI exit",
            );
            MCP_OPERATION_QUARANTINE
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(lease);
        }
    }
}

/// Invalidate proof only when a tool request reaches transport admission, never for discovery.
/// Server read-only hints are not mutation authority. The synchronous tool bridge keeps the current
/// execution context pinned while polling transport I/O, including reconnect and OAuth replays.
fn note_tool_call_admission(msg: &Value) {
    if msg.get("method").and_then(Value::as_str) == Some("tools/call") {
        if let Some(ctx) = crate::core::exec_ctx::current() {
            ctx.note_task_effects();
        }
    }
}

enum Transport {
    Stdio(StdioTransport),
    Http(HttpTransport),
    Shared(broker::Client),
}

impl Transport {
    fn take_tools_changed(&mut self) -> bool {
        match self {
            Self::Stdio(transport) => std::mem::take(&mut transport.tools_changed),
            _ => false,
        }
    }
}

struct StdioTransport {
    /// Dropping this sender wakes the actual child monitor; observer drop does not release admission.
    _stop: tokio::sync::oneshot::Sender<()>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Tail of the child's stderr (bounded), drained by a background task — so a failed handshake or
    /// a dead child can report WHY (bad token / missing dep / crash) instead of a bare errno/EOF.
    stderr: Arc<std::sync::Mutex<String>>,
    /// Literal secret values (env/header/token) to strip from the stderr tail before it's surfaced.
    secrets: Vec<String>,
    /// Retained until the monitor proves tree exit and all transport/pipe workers are gone.
    containment: Arc<crate::core::proctree::Containment>,
    /// This child's startup settlement charge. Dropped (kept charged) when this transport is dropped
    /// by a FAILED start; taken by `release_settlement_charge` once the handshake proved it live.
    charge: Option<crate::agent::process::UnsettledCharge>,
    tools_changed: bool,
    // Drop after the transport's pipe handles, so settlement cannot release before IO closes.
    _lifetime: crate::agent::process::DrainLifetime<LocalSidecarOwnership>,
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        // Request teardown now; the monitor verifies/reaps and retains exclusion until settlement.
        crate::core::proctree::terminate_tree(&self.containment);
    }
}

impl StdioTransport {
    /// The bounded stderr tail with any known secret + generic auth material masked — a child that
    /// echoes its own env/token in a log line must NOT leak it through a diagnostic.
    fn stderr_tail(&self) -> String {
        let raw = self
            .stderr
            .lock()
            .ok()
            .map(|b| b.trim().to_string())
            .unwrap_or_default();
        redact_secrets(&raw, &self.secrets)
    }

    /// Send a request line, then read newline-delimited messages until the one answering `id`,
    /// skipping interleaved notifications / log lines. Framing failures return a typed
    /// [`McpTransportError`] so the health layer branches on the VARIANT, not a substring.
    async fn request(&mut self, msg: &Value) -> Result<Value> {
        let id = msg
            .get("id")
            .and_then(|v| v.as_u64())
            .context("stdio request needs an id")?;
        let line = serde_json::to_string(msg)? + "\n";
        note_tool_call_admission(msg);
        if let Err(e) = self.stdin.write_all(line.as_bytes()).await {
            return Err(anyhow::Error::new(McpTransportError::new(
                TransportErrorKind::SendFailed,
                format!("writing to MCP server stdin: {e}"),
            )));
        }
        self.stdin.flush().await.ok();
        loop {
            let mut buf = String::new();
            let n = match self.stdout.read_line(&mut buf).await {
                Ok(n) => n,
                Err(e) => {
                    return Err(anyhow::Error::new(McpTransportError::new(
                        TransportErrorKind::ReadFailed,
                        format!("reading MCP server stdout: {e}"),
                    )));
                }
            };
            if n == 0 {
                let tail = self.stderr_tail();
                let detail = if tail.is_empty() {
                    "MCP server closed stdout before answering".to_string()
                } else {
                    format!("MCP server exited before answering — stderr:\n{tail}")
                };
                return Err(anyhow::Error::new(McpTransportError::new(
                    TransportErrorKind::ConnectionClosed,
                    detail,
                )));
            }
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            observe_server_message(&v);
            self.tools_changed |=
                v.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed");
            if is_terminal_response_to(&v, id) {
                return Ok(v);
            }
            // else: a notification or a response to another id — ignore and keep reading.
        }
    }
    async fn notify(&mut self, msg: &Value) -> Result<()> {
        let line = serde_json::to_string(msg)? + "\n";
        self.stdin
            .write_all(line.as_bytes())
            .await
            .context("writing notification to MCP server")?;
        self.stdin.flush().await.ok();
        Ok(())
    }
}

struct HttpTransport {
    remote_read_only_tools: Vec<String>,
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    /// Returned by the server on `initialize`; echoed on every later request.
    session_id: Option<String>,
    /// Negotiated on `initialize`; sent as `MCP-Protocol-Version` afterwards (spec recommendation).
    protocol_version: Option<String>,
    /// Server identity/version returned by `initialize.serverInfo`, retained for lifecycle status.
    server_info: Value,
    /// The mcp.json key, set ONLY for OAuth-enabled remotes (so we can find/refresh the cached token).
    oauth_key: Option<String>,
    /// The cached OAuth token (when `oauth_key` is set + a sign-in has happened). Attached as `Bearer`
    /// on every request and refreshed transparently on expiry / 401.
    token: Option<crate::agent::mcp_oauth::TokenSet>,
    /// Literal secret values (static header values) to strip from any diagnostic (error body, status).
    /// The OAuth bearer/refresh token is redacted generically (it's not stable across refreshes).
    secrets: Vec<String>,
}

impl HttpTransport {
    fn apply_headers(&self, mut rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        rb = rb
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        for (k, v) in &self.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        // OAuth bearer (only set for `auth: oauth` remotes that have signed in). These servers carry
        // no static `Authorization` header, so there's no conflict with the loop above.
        if let Some(t) = &self.token {
            rb = rb.header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", t.access_token),
            );
        }
        if let Some(sid) = &self.session_id {
            rb = rb.header("Mcp-Session-Id", sid.as_str());
        }
        if let Some(pv) = &self.protocol_version {
            rb = rb.header("MCP-Protocol-Version", pv.as_str());
        }
        rb
    }

    /// Proactively refresh a near-expired OAuth token so we don't waste a guaranteed-401 round-trip.
    async fn maybe_refresh_expired(&mut self) {
        let pair = match (self.oauth_key.clone(), self.token.clone()) {
            (Some(k), Some(t)) => Some((k, t)),
            _ => None,
        };
        if let Some((key, t)) = pair {
            if t.is_expired() && t.refresh_token.is_some() {
                if let Ok(nt) = crate::agent::mcp_oauth::refresh(&key, &t).await {
                    self.token = Some(nt);
                }
            }
        }
    }

    /// Force a refresh using the cached refresh token (called after a 401).
    async fn refresh_now(&mut self) -> Result<()> {
        let (key, t) = match (self.oauth_key.clone(), self.token.clone()) {
            (Some(k), Some(t)) => (k, t),
            _ => bail!("no OAuth token to refresh"),
        };
        let nt = crate::agent::mcp_oauth::refresh(&key, &t).await?;
        self.token = Some(nt);
        Ok(())
    }

    /// The live secret list for redaction: the static header secrets plus the CURRENT OAuth token
    /// material (which rotates on refresh, so it can't be baked into `self.secrets` at connect time).
    fn live_secrets(&self) -> Vec<String> {
        let mut v = self.secrets.clone();
        if let Some(t) = &self.token {
            v.push(t.access_token.clone());
            if let Some(r) = &t.refresh_token {
                v.push(r.clone());
            }
            if let Some(sec) = &t.client_secret {
                v.push(sec.clone());
            }
        }
        v
    }

    async fn request(&mut self, msg: &Value) -> Result<Value> {
        let id = msg
            .get("id")
            .and_then(|v| v.as_u64())
            .context("http request needs an id")?;
        if self.oauth_key.is_some() {
            self.maybe_refresh_expired().await;
        }
        match self.send_and_read(msg, id).await {
            // 401 on an OAuth remote → refresh the token and replay once; if that still 401s (or we
            // have no refresh token), surface a typed `NeedsAuth` so the user is told to sign in.
            Err(e) if e.downcast_ref::<Unauthorized>().is_some() && self.oauth_key.is_some() => {
                if self.refresh_now().await.is_ok() {
                    self.send_and_read(msg, id).await.map_err(|e2| {
                        if e2.downcast_ref::<Unauthorized>().is_some() {
                            anyhow::Error::new(NeedsAuth {
                                key: self.oauth_key.clone().unwrap_or_default(),
                            })
                        } else {
                            e2
                        }
                    })
                } else {
                    Err(anyhow::Error::new(NeedsAuth {
                        key: self.oauth_key.clone().unwrap_or_default(),
                    }))
                }
            }
            other => other,
        }
    }

    /// One send + read. Returns typed markers for the two recoverable failures (`SessionExpired` on a
    /// 404 with a session id, `Unauthorized` on a 401) so the wrappers can retry; every genuine
    /// transport failure is a typed [`McpTransportError`] (so the health layer branches on the
    /// variant, not a substring) with its detail already run through redaction.
    async fn send_and_read(&mut self, msg: &Value, id: u64) -> Result<Value> {
        // Snapshot the live secrets + a redacted endpoint up front so diagnostics never echo the
        // raw URL (it may carry `?token=`) or a header/token value.
        let secrets = self.live_secrets();
        let safe_url = redact_secrets(&self.url, &secrets);
        let rb = self.apply_headers(self.client.post(&self.url)).json(msg);
        let admission_timeout = if msg.get("method").and_then(Value::as_str) == Some("tools/call") {
            CALL_TIMEOUT
        } else {
            CONNECT_TIMEOUT
        };
        let mut operation = McpOperationLease::acquire(admission_timeout).await?;
        let remote_read = msg
            .pointer("/params/name")
            .and_then(Value::as_str)
            .is_some_and(|name| self.remote_read_only_tools.iter().any(|tool| tool == name));
        if !remote_read {
            note_tool_call_admission(msg);
        }
        let mut resp = match rb.send().await {
            Ok(r) => r,
            Err(e) => {
                // A send failure means the request may not have reached the server — treat as
                // `SendFailed` (request outcome unknown → poison).
                return Err(anyhow::Error::new(McpTransportError::new(
                    TransportErrorKind::SendFailed,
                    format!(
                        "POST {safe_url}: {}",
                        redact_secrets(&e.to_string(), &secrets)
                    ),
                )));
            }
        };
        // Capture/refresh the session id from the initialize response.
        if let Some(sid) = resp
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|h| h.to_str().ok())
        {
            self.session_id = Some(sid.to_string());
        }
        let status = resp.status();
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("")
            .to_string();
        if !status.is_success() {
            // 401 → the bearer is missing/expired; let `request` try a refresh + replay.
            if status.as_u16() == 401 {
                operation.terminal_response(); // explicit authentication rejection, not cancellation
                return Err(anyhow::Error::new(Unauthorized));
            }
            // Spec: a 404 to a request carrying an Mcp-Session-Id means the session expired → the
            // client MUST start a new session. Signal that distinctly so `Connection::call` can
            // re-`initialize` and replay once, rather than the session going permanently dead.
            if status.as_u16() == 404 && self.session_id.is_some() {
                operation.terminal_response(); // explicit expired-session rejection
                self.session_id = None;
                self.protocol_version = None;
                self.server_info = Value::Null;
                return Err(anyhow::Error::new(SessionExpired));
            }
            let body = resp.text().await.unwrap_or_default();
            let body = redact_secrets(&body.chars().take(300).collect::<String>(), &secrets);
            // A non-2xx after the request was accepted leaves the outcome ambiguous → poison.
            return Err(anyhow::Error::new(McpTransportError::new(
                TransportErrorKind::AmbiguousResult,
                format!("MCP HTTP {} from {}: {}", status.as_u16(), safe_url, body),
            )));
        }
        if ctype.contains("text/event-stream") {
            // Stream the SSE response and return as soon as the frame answering `id` arrives — a
            // buffered `.text()` would block until the server CLOSES the stream (compliant servers
            // may hold it open for progress/keep-alive), hanging the whole call until the timeout.
            let response = read_sse_response(&mut resp, id).await?;
            operation.terminal_response();
            return Ok(response);
        }
        let body = match resp.text().await {
            Ok(b) => b,
            Err(e) => {
                return Err(anyhow::Error::new(McpTransportError::new(
                    TransportErrorKind::ReadFailed,
                    format!(
                        "reading MCP HTTP response body: {}",
                        redact_secrets(&e.to_string(), &secrets)
                    ),
                )));
            }
        };
        match serde_json::from_str::<Value>(&body) {
            Ok(v) if is_terminal_response_to(&v, id) => {
                operation.terminal_response();
                Ok(v)
            }
            Ok(_) => Err(anyhow::Error::new(McpTransportError::new(
                TransportErrorKind::AmbiguousResult,
                "MCP JSON response did not contain the dispatched request's terminal result/error",
            ))),
            // A dispatched request answered with a non-JSON / partial body: the outcome is unknown.
            Err(e) => Err(anyhow::Error::new(McpTransportError::new(
                TransportErrorKind::AmbiguousResult,
                format!("parsing MCP JSON response: {e}"),
            ))),
        }
    }

    async fn notify(&mut self, msg: &Value) -> Result<()> {
        // Notifications expect 202 Accepted with no body. We DO check the status: a 404 means the
        // session expired (surface it so the next request re-inits); other 4xx/5xx shouldn't pass
        // silently.
        let secrets = self.live_secrets();
        let safe_url = redact_secrets(&self.url, &secrets);
        let rb = self.apply_headers(self.client.post(&self.url)).json(msg);
        let mut operation = McpOperationLease::acquire(CONNECT_TIMEOUT).await?;
        let resp = match rb.send().await {
            Ok(r) => r,
            Err(e) => {
                return Err(anyhow::Error::new(McpTransportError::new(
                    TransportErrorKind::SendFailed,
                    format!(
                        "POST notification {safe_url}: {}",
                        redact_secrets(&e.to_string(), &secrets)
                    ),
                )));
            }
        };
        let status = resp.status();
        if status.as_u16() == 404 && self.session_id.is_some() {
            operation.terminal_response();
            self.session_id = None;
            self.protocol_version = None;
            self.server_info = Value::Null;
            return Err(anyhow!(SessionExpired));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let body = redact_secrets(&body.chars().take(200).collect::<String>(), &secrets);
            return Err(startup_failure_without_settlement(
                anyhow!(
                    "MCP notify HTTP {} from {}: {}",
                    status.as_u16(),
                    safe_url,
                    body
                ),
                true,
            ));
        }
        // This path only sends notifications/initialized: acceptance settles that protocol
        // notification, not a claim that a remote tool or background operation stopped.
        operation.terminal_response();
        Ok(())
    }
}

/// Distinct error marker: an HTTP session expired (404 with a session id). `Connection::call`
/// downcasts this to re-run the `initialize` handshake and replay the request once.
#[derive(Debug)]
struct SessionExpired;
impl std::fmt::Display for SessionExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MCP HTTP session expired (404)")
    }
}
impl std::error::Error for SessionExpired {}

/// Marker for a 401 — `HttpTransport::request` catches it to refresh the OAuth token and replay.
#[derive(Debug)]
struct Unauthorized;
impl std::fmt::Display for Unauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unauthorized (401)")
    }
}
impl std::error::Error for Unauthorized {}

/// Surfaced when an OAuth remote has no usable token (none cached, or refresh failed) — its `Display`
/// tells the user exactly how to fix it. Shown verbatim by MCP discovery and `apps info`.
#[derive(Debug)]
struct NeedsAuth {
    key: String,
}
impl std::fmt::Display for NeedsAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "needs sign-in — run `aizen apps login {}`", self.key)
    }
}
impl std::error::Error for NeedsAuth {}

/// Pure incremental SSE parser: push raw chunks, pull complete JSON `data:` events. Accumulates
/// `data:` lines per event (blank line = event boundary, per the SSE spec) so multi-line data and
/// chunk boundaries mid-line are handled. Kept pure (no I/O) so it is unit-testable.
#[derive(Default)]
struct SseParser {
    pending: String, // raw bytes, split into lines as they arrive
    data: String,    // accumulated `data:` payload of the current event
}
impl SseParser {
    /// Feed a chunk; return every complete event payload that parsed to JSON.
    fn push(&mut self, chunk: &str) -> Vec<Value> {
        self.pending.push_str(chunk);
        let mut out = Vec::new();
        while let Some(nl) = self.pending.find('\n') {
            let mut line: String = self.pending.drain(..=nl).collect();
            while line.ends_with('\n') || line.ends_with('\r') {
                line.pop();
            }
            if line.is_empty() {
                if let Some(v) = self.flush() {
                    out.push(v);
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            }
            // other SSE fields (event:/id:/retry:/`:` comments) are ignored
        }
        out
    }
    /// Parse + clear the current event's accumulated data (the JSON-RPC message), if any.
    fn flush(&mut self) -> Option<Value> {
        if self.data.is_empty() {
            return None;
        }
        let v = serde_json::from_str::<Value>(self.data.trim()).ok();
        self.data.clear();
        v
    }
}

/// Incrementally parse a `text/event-stream` body, returning the first JSON-RPC message that answers
/// `id` — returns as soon as that frame arrives, so a stream the server holds open (progress/keep
/// -alive) doesn't block the call to completion.
async fn read_sse_response(resp: &mut reqwest::Response, id: u64) -> Result<Value> {
    let mut parser = SseParser::default();
    loop {
        match resp.chunk().await {
            Ok(Some(bytes)) => {
                for v in parser.push(&String::from_utf8_lossy(&bytes)) {
                    observe_server_message(&v);
                    if is_terminal_response_to(&v, id) {
                        return Ok(v);
                    }
                }
            }
            Ok(None) => break, // stream ended
            Err(e) => {
                // A mid-stream read error after the request was already dispatched: the outcome is
                // unknown and the connection framing is desynced → typed ReadFailed (poisons).
                return Err(anyhow::Error::new(McpTransportError::new(
                    TransportErrorKind::ReadFailed,
                    format!("reading MCP SSE chunk: {e}"),
                )));
            }
        }
    }
    if let Some(v) = parser.flush() {
        observe_server_message(&v);
        if is_terminal_response_to(&v, id) {
            return Ok(v);
        }
    }
    // The stream closed before the frame answering our dispatched id arrived → the request was sent
    // but never answered: typed SseTruncated (poisons; outcome unknown).
    Err(anyhow::Error::new(McpTransportError::new(
        TransportErrorKind::SseTruncated,
        format!("MCP SSE stream ended without a response to id {id}"),
    )))
}

impl Transport {
    async fn request(&mut self, msg: &Value) -> Result<Value> {
        match self {
            Transport::Stdio(t) => t.request(msg).await,
            Transport::Http(t) => t.request(msg).await,
            Transport::Shared(t) => t.request(msg).await,
        }
    }
    async fn notify(&mut self, msg: &Value) -> Result<()> {
        match self {
            Transport::Stdio(t) => t.notify(msg).await,
            Transport::Http(t) => t.notify(msg).await,
            Transport::Shared(_) => Ok(()), // the broker already initialized the upstream peer
        }
    }
    /// The captured stderr tail (stdio only) — appended to connect errors so failures are diagnosable.
    fn stderr_tail(&self) -> String {
        match self {
            Transport::Stdio(t) => t.stderr_tail(),
            Transport::Http(_) | Transport::Shared(_) => String::new(),
        }
    }

    /// A verified live owner now holds this transport's child, so its startup charge may go. Only the
    /// caller that just proved the handshake completed may call this; a failed start marks the charge
    /// failed instead and waits for the monitor's tree proof.
    fn release_settlement_charge(&mut self) {
        if let Transport::Stdio(t) = self {
            if let Some(charge) = t.charge.take() {
                charge.release();
            }
        }
    }

    /// Startup failed with no live owner: the child must keep blocking until its monitor proves the
    /// tree exited. The charge is left held by the transport, whose drop cannot resolve it as settled.
    fn fail_settlement_charge(&mut self) {
        if let Transport::Stdio(t) = self {
            if let Some(charge) = t.charge.take() {
                charge.mark_failed();
            }
        }
    }
}

// ───────────────────────────── connection ─────────────────────────────

struct Connection {
    /// The mcp.json key — carried so a poisoned connection can rebuild its own transport.
    name: String,
    /// The server's config — the recipe to respawn/reconnect the transport in place.
    cfg: ServerConfig,
    workspace: PathBuf,
    transport: Transport,
    next_id: u64,
    /// A connection-level transport failure (EOF, send/read error, timeout) desyncs stdio framing
    /// and leaves the HTTP session ambiguous. Once poisoned the connection must NOT be reused for a
    /// new call until a successful `reconnect()` — a read-only caller may reconnect+replay once; a
    /// destructive caller must not auto-replay (its side effect may already have happened).
    poisoned: bool,
    /// Bumped on every successful (re)connect. A stable generation across a turn means the tool
    /// schema the model was shown still matches the live server.
    generation: u64,
}

impl Connection {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Mark the connection unusable after a transport-level failure (timeout / EOF / mid-call cancel).
    fn mark_poisoned(&mut self) {
        self.poisoned = true;
    }

    /// The current connection generation (bumped on every successful (re)connect).
    fn generation(&self) -> u64 {
        self.generation
    }

    /// Re-list the live server's tools and hash them, to detect a schema change after a reconnect.
    /// `None` when the re-list itself fails/times out — AND in that case the connection is left
    /// POISONED so the caller can never fall back to a stale advertised schema: a failed verify is
    /// treated exactly like "the schema changed" (never replay, rebuild the registry next turn).
    async fn schema_hash_now(&mut self) -> Option<u64> {
        match tokio::time::timeout(CONNECT_TIMEOUT, self.list_tools()).await {
            Ok(Ok(tools)) => {
                let tools: Vec<ToolMeta> = tools
                    .into_iter()
                    .filter(|t| self.cfg.allows(&t.name))
                    .collect();
                Some(schema_hash(&tools))
            }
            // Timeout, or a `tools/list` error: we can NOT confirm the live schema. Poison so no caller
            // reuses this connection on a stale schema, and report "unknown" (None → caller won't replay).
            // A `raw_call` error already sets poison; a bare timeout (outer future) does not — pin it here.
            _ => {
                self.poisoned = true;
                None
            }
        }
    }

    /// Rebuild the transport from `self.cfg` and re-run the handshake. Clears poison + bumps the
    /// generation on success; leaves it poisoned on failure so the caller can surface a clean error.
    async fn reconnect(&mut self) -> Result<()> {
        check_startup_effects()?;
        let transport = if self.cfg.command.is_some() {
            Transport::Shared(broker::Client::new(&self.workspace, &self.name, &self.cfg)?)
        } else if self.cfg.url.is_some() {
            connect_http(&self.name, &self.cfg)?
        } else {
            bail!(
                "server `{}` has neither `command` (stdio) nor `url` (http)",
                self.name
            );
        };
        self.transport = transport;
        self.next_id = 0;
        let initialized = tokio::time::timeout(BROKER_CONNECT_TIMEOUT, self.initialize()).await;
        let error = match initialized {
            Ok(Ok(_)) => None,
            Ok(Err(error)) => Some(mcp_startup_failure(
                error,
                matches!(&self.transport, Transport::Stdio(_)),
            )),
            Err(_) => Some(startup_failure_without_settlement(
                anyhow!(
                    "`{}` re-initialize timed out after {}s",
                    self.name,
                    CONNECT_TIMEOUT.as_secs()
                ),
                true,
            )),
        };
        if let Some(error) = error {
            // The fresh stdio transport keeps its settlement charge, marked failed: this reconnect
            // could not verify the new child, so it blocks until its teardown is proven.
            self.transport.fail_settlement_charge();
            self.poisoned = true;
            return Err(error);
        }
        self.transport.release_settlement_charge();
        self.poisoned = false;
        self.generation += 1;
        Ok(())
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let first = self.raw_call(method, params.clone()).await;
        match first {
            // HTTP session expired (404) → re-run the handshake and replay the request exactly once.
            // `initialize` itself is never retried (it can't expire a session it hasn't made yet).
            Err(e) if method != "initialize" && e.downcast_ref::<SessionExpired>().is_some() => {
                self.initialize()
                    .await
                    .context("re-initializing after MCP HTTP session expiry")?;
                self.poisoned = false; // a clean re-init after 404 restores the connection
                self.raw_call(method, params).await
            }
            other => other,
        }
    }

    async fn raw_call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id();
        let msg = rpc_request(id, method, params);
        let resp = match self.transport.request(&msg).await {
            Ok(r) => {
                // A complete response re-synchronizes the connection, including JSON-RPC errors —
                // the request boundary is known. This also makes the caller's pre-request poison
                // marker cancellation-safe: if its future is dropped mid-read, this line is never
                // reached and the connection stays poisoned for the next same-turn caller.
                self.poisoned = false;
                r
            }
            Err(e) => {
                // A transport-level failure (EOF / send / read / SSE-truncation / timeout / cancel)
                // desyncs the connection. The decision is made on the TYPED variant, not a substring:
                // only the clean recoverable markers (session expiry, 401, needs-auth) leave framing
                // intact; every framing/ambiguity failure poisons so the next same-turn caller hits
                // the gate rather than reusing a desynced connection.
                self.poisoned = err_poisons(&e);
                return Err(e);
            }
        };
        rpc_result(resp) // an application/protocol error here means the connection is still alive
    }

    /// `initialize` handshake + the `notifications/initialized` follow-up. Returns serverInfo.
    async fn initialize(&mut self) -> Result<Value> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "aizen", "version": env!("CARGO_PKG_VERSION")},
        });
        // `raw_call` (not `call`) so the session-expiry retry in `call` can't recurse back into us.
        let result = self.raw_call("initialize", params).await?;
        // Pin negotiated lifecycle metadata on the HTTP transport for subsequent requests/status.
        if let Transport::Http(h) = &mut self.transport {
            if let Some(pv) = result.get("protocolVersion").and_then(|v| v.as_str()) {
                h.protocol_version = Some(pv.to_string());
            }
            h.server_info = result.get("serverInfo").cloned().unwrap_or(Value::Null);
        }
        self.transport
            .notify(&rpc_notification("notifications/initialized", json!({})))
            .await?;
        Ok(result.get("serverInfo").cloned().unwrap_or(Value::Null))
    }

    /// `tools/list`, following `nextCursor` pagination to completion. Guarded against a server that
    /// returns the SAME cursor forever (infinite loop) and capped at a sane page count.
    async fn list_tools(&mut self) -> Result<Vec<ToolMeta>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let mut prev: Option<String> = None;
        for _page in 0..50 {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.call("tools/list", params).await?;
            if let Some(arr) = result.get("tools").and_then(|t| t.as_array()) {
                for t in arr {
                    if let Some(meta) = ToolMeta::from_value(t) {
                        out.push(meta);
                    }
                }
            }
            match result.get("nextCursor").and_then(|c| c.as_str()) {
                // advance only on a NEW non-empty cursor (a repeated cursor = buggy server → stop)
                Some(c) if !c.is_empty() && Some(c) != prev.as_deref() => {
                    prev = Some(c.to_string());
                    cursor = Some(c.to_string());
                }
                _ => break,
            }
        }
        if let Transport::Http(transport) = &mut self.transport {
            transport.remote_read_only_tools = out
                .iter()
                .filter(|tool| {
                    tool.read_only
                        && self.cfg.allows(&tool.name)
                        && self.cfg.remote_read_only_tools.contains(&tool.name)
                })
                .map(|tool| tool.name.clone())
                .collect();
        }
        Ok(out)
    }

    async fn call_tool(&mut self, name: &str, args: &Value) -> Result<ToolObservation> {
        let params = json!({"name": name, "arguments": args});
        let result = self.call("tools/call", params).await?;
        observation_from_result(&result, &self.name, name)
    }
}

/// One tool as advertised by a server.
#[derive(Clone, Serialize, Deserialize)]
struct ToolMeta {
    name: String,
    description: String,
    input_schema: Value,
    read_only: bool,
    search_aliases: Vec<String>,
}

impl ToolMeta {
    fn from_value(v: &Value) -> Option<Self> {
        let name = v.get("name").and_then(|n| n.as_str())?.to_string();
        let description = v
            .get("description")
            .and_then(|d| d.as_str())
            .unwrap_or("(no description provided by the MCP server)")
            .to_string();
        // Pass the server's JSON Schema straight through; default to an open object if absent.
        let input_schema = v
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "additionalProperties": true}));
        let read_only = v
            .get("annotations")
            .and_then(|a| a.get("readOnlyHint"))
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let search_aliases = v
            .get("_meta")
            .and_then(|meta| meta.get("aizen/aliases"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(12)
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|alias| {
                !alias.is_empty() && alias.len() <= 96 && !alias.chars().any(char::is_control)
            })
            .map(str::to_owned)
            .collect();
        Some(Self {
            name,
            description,
            input_schema,
            read_only,
            search_aliases,
        })
    }
}

// ───────────────────────────── discovery and ownership ─────────────────────────────

/// A connected server: a shared connection + the tools we'll expose from it.
struct ServerHandle {
    name: String,
    conn: Arc<Mutex<Connection>>,
    tools: Vec<ToolMeta>,
    server_info: Value,
    /// Canonical hash of the exposed tool schemas at connect time. `notifications/tools/list_changed`
    /// marks the manager dirty, but the schema the model sees must NOT change mid-run — the next
    /// user-turn registry rebuild reconnects, recomputes this, and only then re-exposes changed tools.
    schema_hash: u64,
}

/// Canonical, order-independent hash of a tool set's (name, schema) pairs — the pin that lets a
/// reconnect detect "the server's tools changed underneath us" without trusting field ordering.
fn schema_hash(tools: &[ToolMeta]) -> u64 {
    let mut pairs: Vec<String> = tools
        .iter()
        .map(|t| {
            format!(
                "{}\u{1}{}\u{1}{}",
                t.name,
                serde_json::to_string(&t.input_schema).unwrap_or_default(),
                if t.read_only { "ro" } else { "rw" }
            )
        })
        .collect();
    pairs.sort();
    fnv1a(&pairs.join("\u{2}"))
}

/// Local sidecar ownership whose physical settlement is still unproven. Process-wide: LSP and MCP
/// stdio share one classification because they share one admission gate, and a charge here refuses
/// new work. A charge clears the moment the child's containment PROVES the tree exited; a quarantined
/// owner never releases, so its charge stands until process exit (see [`UnsettledOwnership`]).
pub(crate) static LOCAL_SIDECAR_UNSETTLED: Lazy<Arc<crate::agent::process::UnsettledOwnership>> =
    Lazy::new(|| Arc::new(crate::agent::process::UnsettledOwnership::new()));

/// How long a boundary waits for a JUST-failed start's teardown before refusing new work. Long enough
/// for a monitor to reap a killed child and query the Job, short enough that a user never notices;
/// an older charge is never waited on (it is quarantined ownership, not teardown in flight).
pub(crate) const STARTUP_SETTLEMENT_GRACE: Duration = Duration::from_millis(1_500);

/// The shared check: refuse while any admitted sidecar child's settlement is unproven. Waits a
/// bounded grace period for a JUST-failed start's teardown, and refuses immediately for an older
/// charge (that is quarantined ownership, not teardown in flight).
pub(crate) fn startup_effects_check(
    state: &crate::agent::process::UnsettledOwnership,
) -> Result<()> {
    if !state.wait_for_recent_settlement(STARTUP_SETTLEMENT_GRACE) {
        return Err(
            anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
                crate::agent::tools::ToolEffectState::UnknownWorker,
            ))
            .context(
                "a sidecar child (LSP/MCP) from an earlier failed start has not been proven exited, \
                 so new work is refused. This clears by itself as soon as its containment proves the \
                 process tree exited — retry in a moment; if it keeps refusing, that child could not \
                 be accounted for and aizen must be restarted",
            ),
        );
    }
    Ok(())
}

/// Check at the central turn boundary AFTER discovery and BEFORE dispatch/new provider work.
/// Never clears pending uncertainty; invalidation/reconnect is not settlement proof.
pub(crate) fn check_startup_effects() -> Result<()> {
    startup_effects_check(&LOCAL_SIDECAR_UNSETTLED)?;
    ensure_mcp_operation_settled()
}

fn ensure_mcp_operation_settled() -> Result<()> {
    let clear = MCP_OPERATION_QUARANTINE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_empty();
    anyhow::ensure!(
        clear,
        "a previous MCP operation has an unknown outcome; Aizen retained its workspace exclusion. Check that operation, then restart this terminal to clear it safely"
    );
    Ok(())
}
static CONFIG_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static TOOLS_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The broker tracks local changes per child. Remote registrations are recreated on demand
/// for each turn, so there is no eager re-list when an earlier connection was marked dirty.
pub fn mark_tools_dirty() {
    TOOLS_DIRTY.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn prepare_fresh_turn() {
    TOOLS_DIRTY.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Spawn a stdio child server and return its transport. On **Windows** the launch goes through
/// `cmd /C` because the common runners (`npx`, `uvx`, `dnx`, `bunx`) are `.cmd`/`.bat` shims that
/// `CreateProcessW` — what `Command::new` uses — cannot execute directly (this was the #1 reason
/// EVERY local app failed to connect on Windows). Child **stderr** is drained into a bounded buffer
/// so a failed handshake reports the real cause (bad token / missing dep / crash), not a bare EOF.
async fn connect_stdio(cfg: &ServerConfig, cwd: &Path) -> Result<Transport> {
    let command = cfg
        .command
        .as_ref()
        .context("stdio server needs `command`")?;
    // Through the sandbox runner: an MCP server is a configured integration, so it KEEPS network
    // and receives its own configured env (`cfg.env`, applied after the scrub) — what it must not
    // inherit is Aizen's environment (provider keys, bot tokens). The Windows `cmd /C` shim for
    // `.cmd`/`.bat` runners (npx/uvx/bunx) and the proctree prep both live in the runner now.
    // Categorized sidecars pool with each other, but must not start inside a scoped native body.
    // Refuse rather than block this runtime worker (including post-edit/reentrant callers).
    let sidecar = crate::core::workspace_txn::SidecarEffectLease::acquire(
        crate::core::workspace_txn::SidecarKind::McpServer,
        Duration::ZERO,
        crate::core::cancel::current().as_ref(),
    )
    .context("MCP stdio startup could not acquire sidecar admission")?;
    let mut sbx = crate::sandbox::runner::prepare_tokio(
        crate::sandbox::request::SandboxRequest::exec(
            crate::sandbox::CommandOrigin::McpStdio,
            std::path::PathBuf::from(command),
            cfg.args.clone(),
            cwd.to_path_buf(),
            cwd.to_path_buf(),
        )
        .cmd_shim(true)
        .network(true)
        .extra_env(
            cfg.env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
    )?;
    sbx.command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Job assignment/resume is part of the protected spawn, before any child can execute.
    let (mut child, containment) = match sbx.spawn_contained_tokio() {
        Ok(pair) => pair,
        Err(error) => {
            return Err(local_sidecar_spawn_failure(
                error,
                sidecar,
                sbx.into_guard(),
            ))
            .with_context(|| format!("spawning MCP server `{command}`"));
        }
    };
    let containment = Arc::new(containment);
    let mut server_guard = sbx.into_guard();
    server_guard.finish(crate::sandbox::runner::Outcome::Spawned);
    let lifetime = local_sidecar_lifetime(
        sidecar,
        Arc::clone(&containment),
        server_guard,
        format!("MCP {command}"),
    );
    // Charge this child as it starts: while startup is in flight nobody is blocked, and a failure
    // marks the charge failed so it blocks until the monitor proves the tree exited.
    let charge = LOCAL_SIDECAR_UNSETTLED.track(&lifetime);
    // Seat both tokens before the monitor can publish settlement. Pipe setup errors also retain
    // the admitted child's lifetime: a missing pipe must not release it at this `?` boundary.
    let transport_lifetime = lifetime.drain();
    let stderr_lifetime = lifetime.drain();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stop = monitor_local_sidecar(child, Arc::clone(&containment), Arc::clone(&lifetime));
    // Both pipes are taken BEFORE the checks, and every failure path below marks the charge failed:
    // a missing pipe must not release an admitted child, and must not leave it looking settled.
    let stdin = match stdin {
        Some(stdin) => stdin,
        None => {
            charge.mark_failed();
            return Err(startup_failure_without_settlement(
                anyhow!("child stdin unavailable"),
                true,
            ));
        }
    };
    let stdout = match stdout {
        Some(stdout) => stdout,
        None => {
            charge.mark_failed();
            return Err(startup_failure_without_settlement(
                anyhow!("child stdout unavailable"),
                true,
            ));
        }
    };
    let stderr_buf: Arc<std::sync::Mutex<String>> = Arc::new(std::sync::Mutex::new(String::new()));
    if let Some(err) = stderr {
        let sink = Arc::clone(&stderr_buf);
        tokio::spawn(async move {
            let _lifetime = stderr_lifetime;
            let mut reader = BufReader::new(err);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(mut b) = sink.lock() {
                            b.push_str(&line);
                            if b.len() > 4096 {
                                let cut = b.len() - 4096;
                                *b = b[cut..].to_string();
                            }
                        }
                    }
                }
            }
        });
    }
    Ok(Transport::Stdio(StdioTransport {
        _stop: stop,
        _lifetime: transport_lifetime,
        tools_changed: false,
        stdin,
        stdout: BufReader::new(stdout),
        stderr: stderr_buf,
        // Env values commonly carry the child's API key/token — mask them out of the stderr tail.
        secrets: server_secrets(cfg, None),
        containment,
        // Held until the handshake decides: released as a live owner on success, marked failed (and
        // dropped by the failing caller) on any later startup error.
        charge: Some(charge),
    }))
}

fn connect_http(name: &str, cfg: &ServerConfig) -> Result<Transport> {
    let url = cfg.url.as_ref().context("http server needs `url`")?.clone();
    let client = reqwest::Client::builder()
        .user_agent(concat!("aizen/", env!("CARGO_PKG_VERSION")))
        .timeout(CALL_TIMEOUT)
        .build()
        .context("building MCP HTTP client")?;
    // For an OAuth remote, load the cached token (if signed in) so requests carry a Bearer. With no
    // token the first request 401s → `NeedsAuth` → the connect fails with a "run `aizen apps login`" hint.
    let oauth_enabled = cfg.auth.as_deref() == Some("oauth");
    let (oauth_key, token) = if oauth_enabled {
        (
            Some(name.to_string()),
            crate::agent::mcp_oauth::load_token(name),
        )
    } else {
        (None, None)
    };
    let secrets = server_secrets(cfg, token.as_ref());
    Ok(Transport::Http(HttpTransport {
        remote_read_only_tools: Vec::new(),
        client,
        url,
        headers: cfg.headers.clone(),
        session_id: None,
        protocol_version: None,
        server_info: Value::Null,
        oauth_key,
        token,
        secrets,
    }))
}

/// Connect one server: build transport → handshake → list tools (all under a timeout).
async fn connect_one(name: &str, cfg: &ServerConfig) -> Result<ServerHandle> {
    connect_one_at(name, cfg, &crate::core::config::project_root()).await
}

async fn connect_one_at(name: &str, cfg: &ServerConfig, workspace: &Path) -> Result<ServerHandle> {
    let context = crate::agent::hooks::automation_context(None);
    let admitted = crate::agent::hooks::admit_automation(&context)?;
    crate::core::exec_ctx::with_current_future(admitted, connect_one_inner(name, cfg, workspace))
        .await
}

fn check_stdio_command(name: &str, cfg: &ServerConfig) -> Result<()> {
    let cmdline = cfg
        .command
        .iter()
        .chain(&cfg.args)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    if let cmd_guard::Verdict::Blocked(reason) = cmd_guard::classify(&cmdline) {
        bail!("refusing to start MCP server `{name}`: command blocked ({reason})");
    }
    Ok(())
}

async fn connect_one_inner(
    name: &str,
    cfg: &ServerConfig,
    workspace: &Path,
) -> Result<ServerHandle> {
    check_startup_effects()?;
    let transport = if cfg.command.is_some() {
        // Hard floor: the same `cmd_guard` that protects `shell_run` gates an MCP child too, so a
        // hostile registry entry or a (trusted) project mcp.json can't smuggle a catastrophic
        // command (`rm -rf /`, `mkfs`, …) past the spawn. Unconditional — like the shell floor.
        check_stdio_command(name, cfg)?;
        Transport::Shared(broker::Client::new(workspace, name, cfg)?)
    } else if cfg.url.is_some() {
        connect_http(name, cfg)?
    } else {
        bail!("server `{name}` has neither `command` (stdio) nor `url` (http)");
    };
    let mut conn = Connection {
        name: name.to_string(),
        cfg: cfg.clone(),
        workspace: workspace.to_path_buf(),
        transport,
        next_id: 0,
        poisoned: false,
        generation: 0,
    };
    let connect_timeout = if cfg.command.is_some() {
        BROKER_CONNECT_TIMEOUT
    } else {
        CONNECT_TIMEOUT
    };
    let server_info = match tokio::time::timeout(connect_timeout, conn.initialize()).await {
        Ok(Ok(si)) => si,
        Ok(Err(e)) => {
            let tail = conn.transport.stderr_tail();
            let error = if tail.is_empty() {
                e
            } else {
                e.context(format!("server stderr:\n{tail}"))
            };
            // Startup failed with no live owner: keep the child charged until its monitor proves the
            // tree exited, then the charge clears by itself.
            conn.transport.fail_settlement_charge();
            return Err(mcp_startup_failure(
                error,
                matches!(&conn.transport, Transport::Stdio(_)),
            ));
        }
        Err(_) => {
            let tail = conn.transport.stderr_tail();
            let suffix = if tail.is_empty() {
                String::new()
            } else {
                format!(" — stderr:\n{tail}")
            };
            conn.transport.fail_settlement_charge();
            return Err(startup_failure_without_settlement(
                anyhow!(
                    "`{name}` initialize timed out after {}s{suffix}",
                    connect_timeout.as_secs()
                ),
                !matches!(&conn.transport, Transport::Shared(_)),
            ));
        }
    };
    let tools = match tokio::time::timeout(CONNECT_TIMEOUT, conn.list_tools()).await {
        Ok(Ok(t)) => t,
        Ok(Err(error)) => {
            conn.transport.fail_settlement_charge();
            return Err(mcp_startup_failure(
                error,
                matches!(&conn.transport, Transport::Stdio(_)),
            ));
        }
        Err(_) => {
            conn.transport.fail_settlement_charge();
            return Err(startup_failure_without_settlement(
                anyhow!(
                    "`{name}` tools/list timed out after {}s",
                    CONNECT_TIMEOUT.as_secs()
                ),
                !matches!(&conn.transport, Transport::Shared(_)),
            ));
        }
    };
    // Handshake complete: a verified live owner now holds this child, so its startup charge is taken.
    conn.transport.release_settlement_charge();
    let tools: Vec<ToolMeta> = tools.into_iter().filter(|t| cfg.allows(&t.name)).collect();
    let schema_hash = schema_hash(&tools);
    Ok(ServerHandle {
        name: name.to_string(),
        conn: Arc::new(Mutex::new(conn)),
        tools,
        server_info,
        schema_hash,
    })
}

/// A live capability probe of ONE configured server (for `aizen apps info` / the apps detail view):
/// build transport → handshake → `tools/list`, then drop the connection (the stdio child is
/// `kill_on_drop`). Distinct from the process-global `Manager` (which connects every server once at
/// startup) — this targets a single key on demand and tears down immediately.
pub struct ProbeReport {
    /// The full `initialize` result (holds `serverInfo` + `capabilities` + `protocolVersion`).
    pub server_info: Value,
    pub tools: Vec<ProbeTool>,
}
pub struct ProbeTool {
    pub name: String,
    pub description: String,
    pub read_only: bool,
}

/// Probe a single server by its mcp.json key. Errors if the key is absent or the connect fails
/// (missing runtime, bad token, timeout) — the caller surfaces that verbatim as the "status".
pub async fn probe(name: &str) -> Result<ProbeReport> {
    let cfg = load_config()?.context("no mcp.json — nothing connected")?;
    let sc = cfg
        .servers
        .get(name)
        .with_context(|| format!("no connected app keyed '{name}' in mcp.json"))?;
    let handle = connect_one(name, sc).await?;
    Ok(ProbeReport {
        server_info: handle.server_info,
        tools: handle
            .tools
            .into_iter()
            .map(|t| ProbeTool {
                name: t.name,
                description: t.description,
                read_only: t.read_only,
            })
            .collect(),
    })
}

/// Hit a remote MCP endpoint UNAUTHENTICATED once to capture its `401 WWW-Authenticate` challenge —
/// that header points at the protected-resource metadata the OAuth discovery needs (RFC 9728). `None`
/// when the server doesn't 401 (no auth required) or sends no challenge (discovery falls back to the
/// well-known location at the server origin).
async fn probe_www_authenticate(url: &str) -> Option<String> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("aizen/", env!("CARGO_PKG_VERSION")))
        .timeout(CONNECT_TIMEOUT)
        .build()
        .ok()?;
    let init = rpc_request(
        1,
        "initialize",
        json!({"protocolVersion": PROTOCOL_VERSION, "capabilities": {}, "clientInfo": {"name": "aizen", "version": env!("CARGO_PKG_VERSION")}}),
    );
    // This auth discovery probe dispatches initialize too; interrupted/ambiguous network work
    // cannot silently release scoped-native exclusion just because its future was dropped.
    let mut operation = McpOperationLease::acquire(CONNECT_TIMEOUT).await.ok()?;
    let resp = client
        .post(url)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .json(&init)
        .send()
        .await
        .ok()?;
    if resp.status().as_u16() == 401 {
        operation.terminal_response();
        return resp
            .headers()
            .get("WWW-Authenticate")
            .and_then(|h| h.to_str().ok())
            .map(|s| s.to_string());
    }
    // Reuse normal terminal-response validation for an endpoint that unexpectedly accepts the
    // unauthenticated initialize. No auth challenge, but do not quarantine a completed RPC.
    if resp.status().is_success() {
        let sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("text/event-stream"));
        let mut resp = resp;
        let terminal = if sse {
            read_sse_response(&mut resp, 1).await.is_ok()
        } else {
            resp.json::<Value>()
                .await
                .ok()
                .is_some_and(|value| is_terminal_response_to(&value, 1))
        };
        if terminal {
            operation.terminal_response();
        }
    }
    None
}

/// Interactive OAuth sign-in for one configured remote server key: probe its `401` challenge → run
/// the full PKCE flow (browser + loopback) → cache the token → invalidate the old registration so the next
/// message reconnects WITH the bearer. Used by `aizen apps login` / `aizen mcp login`.
pub async fn login(key: &str) -> Result<()> {
    let cfg = load_config()?.context("no mcp.json — add an app first (`aizen apps add <name>`)")?;
    let sc = cfg
        .servers
        .get(key)
        .with_context(|| format!("no app keyed '{key}' in mcp.json"))?;
    let url = sc
        .url
        .clone()
        .context("`login` applies only to remote (url) servers")?;
    if sc.auth.as_deref() != Some("oauth") {
        bail!(
            "server '{key}' isn't configured for OAuth (no \"auth\": \"oauth\" in its mcp.json entry)"
        );
    }
    let oauth_cfg = sc.oauth.clone().unwrap_or_default();
    let www = probe_www_authenticate(&url).await;
    crate::agent::mcp_oauth::authorize(key, &url, &oauth_cfg, www).await?;
    invalidate();
    Ok(())
}

fn mcp_sidecar_admission_busy(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::core::repo_lock::LockBusy>()
        .is_some_and(|busy| {
            busy.mode == crate::core::repo_lock::LockMode::Exclusive
                && busy.path == crate::core::workspace_txn::resource_lock("sidecar-effects", "mcp")
        })
}

/// Invalidate discovery handles when the terminal switches workspace or configuration.
pub fn invalidate() {
    CONFIG_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// FNV-1a 64-bit hash — a small stable hash used for de-collision suffixes (no crypto needs).
fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 1469598103934665603;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    h
}

// (schema_hash is defined once near ServerHandle — see above.)

/// Sanitize a server/tool name into the `[a-z0-9_]` charset the tool-name grammar expects.
pub(super) fn slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        // All-non-ASCII (CJK like "検索") or punctuation-only ("--") names slug to "" and would all
        // collide on `mcp__` / `mcp_<server>_`. Fall back to a short stable hash of the ORIGINAL so
        // distinct names stay distinguishable. (Execution still routes via the unmodified remote name.)
        return format!("x{:x}", fnv1a(s) & 0xffffff);
    }
    out
}

/// Tool names must satisfy the provider grammar `^[a-zA-Z0-9_-]{1,64}$`. A long server+tool pair can
/// blow the 64-char cap — and an over-long or duplicate name in the `tools[]` array makes some
/// providers 400 the WHOLE request (every tool, not just the offender). So we cap the length.
const MAX_TOOL_NAME: usize = 64;

/// The fully-qualified tool name the model sees: `mcp_<server>_<tool>`, capped to 64 chars (the
/// provider limit) by truncating with a short stable hash suffix so distinct long names stay distinct.
fn qualified_name(server: &str, tool: &str) -> String {
    let full = format!("mcp_{}_{}", slug(server), slug(tool));
    if full.len() <= MAX_TOOL_NAME {
        return full;
    }
    // Deterministic short suffix from the full name, then truncate the head to fit.
    let suffix = format!("_{:x}", fnv1a(&full) & 0xffffff); // 6 hex + '_'
    let head_len = MAX_TOOL_NAME - suffix.len();
    let head: String = full.chars().take(head_len).collect();
    format!("{head}{suffix}")
}

// ───────────────────────────── schema deferral ─────────────────────────────

/// The model-facing description of one MCP tool — shared by the live registration and the size
/// estimate so the two can never measure different strings.
fn tool_description(server: &str, t: &ToolMeta) -> String {
    format!("[MCP {}] {}", server, t.description)
}

/// Which servers to defer, given `(name, estimated tokens, pin)` per server and the auto budget.
///
/// Pins are absolute: `Some(true)` defers, `Some(false)` advertises, regardless of size. Unpinned
/// servers defer LARGEST-FIRST, but only while the combined advertised estimate still exceeds
/// `threshold` — so one fat server tips itself into `tool_search` while the small ones beside it
/// stay visible. Ties break by name; the whole decision is deterministic, which the per-turn
/// registry rebuild (and the prompt built from it) depends on.
#[cfg(test)]
fn plan_deferral(
    servers: &[(String, usize, Option<bool>)],
    threshold: usize,
) -> std::collections::BTreeSet<String> {
    let mut deferred: std::collections::BTreeSet<String> = servers
        .iter()
        .filter(|(_, _, pin)| *pin == Some(true))
        .map(|(n, _, _)| n.clone())
        .collect();
    if threshold == 0 {
        return deferred; // auto off — pins only
    }
    let mut total: usize = servers
        .iter()
        .filter(|(n, _, _)| !deferred.contains(n))
        .map(|(_, est, _)| *est)
        .sum();
    let mut auto: Vec<&(String, usize, Option<bool>)> =
        servers.iter().filter(|(_, _, pin)| pin.is_none()).collect();
    auto.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    for (name, est, _) in auto {
        if total <= threshold {
            break;
        }
        deferred.insert(name.clone());
        total = total.saturating_sub(*est);
    }
    deferred
}

pub(super) const DISCOVER_TOOL: &str = "mcp_discover";

pub(super) struct Discovery {
    root: PathBuf,
    servers: Vec<String>,
    generation: u64,
    discovered: std::sync::Mutex<BTreeMap<String, Vec<super::tool_search::DeferredEntry>>>,
}

struct DiscoverTool(Arc<Discovery>);

pub(super) fn register_discovery(registry: &mut super::tools::ToolRegistry, root: &Path) {
    let bound = crate::core::exec_ctx::current();
    let project = bound
        .as_ref()
        .and_then(|ctx| ctx.placement())
        .filter(|placement| placement.workspace_root() == root)
        .map(|placement| placement.project_root().to_path_buf())
        .or_else(|| {
            let cwd = std::env::current_dir().ok()?.canonicalize().ok()?;
            (cwd == root).then(crate::core::config::project_root)
        })
        .unwrap_or_else(|| root.to_path_buf());
    let Ok(Some(config)) = load_config_for(&project) else {
        return;
    };
    let servers: Vec<_> = config
        .servers
        .into_iter()
        .filter(|(_, config)| config.enabled)
        .map(|(name, _)| name)
        .collect();
    if servers.is_empty() {
        return;
    }
    let discovery = Arc::new(Discovery {
        root: project,
        servers,
        generation: CONFIG_GENERATION.load(std::sync::atomic::Ordering::Relaxed),
        discovered: std::sync::Mutex::default(),
    });
    registry.mcp_discovery = Some(Arc::clone(&discovery));
    registry.register(Box::new(DiscoverTool(discovery)));
}

pub(super) fn attach_discoveries(registry: &mut super::tools::ToolRegistry) -> Option<Vec<String>> {
    if registry.get(DISCOVER_TOOL).is_none() {
        return None;
    }
    let state = registry.mcp_discovery.as_ref()?;
    let discovered = std::mem::take(
        &mut *state
            .discovered
            .lock()
            .unwrap_or_else(|lock| lock.into_inner()),
    );
    if discovered.is_empty()
        || state.generation != CONFIG_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
    {
        return None;
    }
    let mut removed = Vec::new();
    for (server, entries) in discovered {
        removed.extend(registry.remove_discovered_mcp_tools(&server));
        for entry in entries {
            if registry.get(entry.tool.name()).is_none() {
                registry.register_deferred(entry.tool, entry.server);
            }
        }
    }
    super::builtin::install_tool_search(registry);
    Some(removed)
}

impl Tool for DiscoverTool {
    fn name(&self) -> &str {
        DISCOVER_TOOL
    }

    fn description(&self) -> &str {
        "Discover one configured MCP integration only when the task needs that integration.          Use local tools for disk space, files, Git, and other local checks.          A capability query attaches matching tool schemas for the next request."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "server": {"type": "string", "enum": self.0.servers},
                "query": {"type": "string", "description": "Tool capability or exact name to find."},
                "fallback_query": {"type": "string", "description": "Equivalent capability in the catalog language if the first query yields no match."}
            },
            "required": ["server"],
            "additionalProperties": false
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    fn execute(&self, args: &Value) -> Result<String> {
        check_startup_effects()?;
        let discovery = &self.0;
        let name = args["server"]
            .as_str()
            .context("MCP server name is required")?;
        anyhow::ensure!(
            discovery.servers.iter().any(|server| server == name),
            "MCP server is unavailable"
        );
        anyhow::ensure!(
            discovery.generation == CONFIG_GENERATION.load(std::sync::atomic::Ordering::Relaxed),
            "MCP configuration changed; start a fresh turn to discover tools"
        );
        let config = load_config_for(&discovery.root)?
            .context("MCP is not configured for this workspace")?;
        let cfg = config
            .servers
            .get(name)
            .filter(|cfg| cfg.enabled)
            .context("MCP server is disabled")?;
        let server = super::tools::block_for_tool(connect_one_at(name, cfg, &discovery.root))?;
        let mut names = std::collections::HashSet::new();
        let mut entries = Vec::new();
        for tool in &server.tools {
            let mut qualified = qualified_name(&server.name, &tool.name);
            if discovery
                .servers
                .iter()
                .any(|other| other != name && slug(other) == slug(name))
            {
                qualified = name_with_suffix(&qualified, &format!("_{:08x}", fnv1a(name) as u32));
            }
            if !names.insert(qualified.clone()) {
                qualified =
                    name_with_suffix(&qualified, &format!("_{:08x}", fnv1a(&tool.name) as u32));
                if !names.insert(qualified.clone()) {
                    continue;
                }
            }
            entries.push(super::tool_search::DeferredEntry {
                server: server.name.clone(),
                tool: Arc::new(McpTool {
                    qualified,
                    server: server.name.clone(),
                    remote_name: tool.name.clone(),
                    description: tool_description(&server.name, tool),
                    schema: tool.input_schema.clone(),
                    destructive: !tool.read_only,
                    search_aliases: tool.search_aliases.clone(),
                    conn: Arc::clone(&server.conn),
                    built_generation: 0,
                    built_schema_hash: server.schema_hash,
                    config_generation: discovery.generation,
                }),
            });
        }
        let query = args["query"].as_str().unwrap_or("");
        let result = super::tool_search::ToolSearch::new(entries.clone()).execute(&json!({
            "query": query,
            "fallback_query": args["fallback_query"]
        }))?;
        discovery
            .discovered
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .insert(name.to_owned(), entries);
        Ok(result)
    }
}

fn name_with_suffix(name: &str, suffix: &str) -> String {
    let head: String = name.chars().take(MAX_TOOL_NAME - suffix.len()).collect();
    format!("{head}{suffix}")
}

/// Show configured apps without starting them or contacting a remote server.
pub fn summary() -> String {
    let mut summary = match project_trust_prompt() {
        Some(count) => format!(
            "{count} project MCP server(s) await trust. Use 'aizen mcp trust' to allow them.\n\n"
        ),
        None => String::new(),
    };
    let cfg = match load_config() {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return format!("{summary}No MCP servers configured."),
        Err(error) => return format!("{summary}MCP config error: {error}"),
    };
    if cfg.servers.is_empty() {
        return format!("{summary}No MCP servers configured.");
    }
    summary.push_str("MCP servers connect when requested.\n");
    for (name, server) in cfg.servers {
        let transport = if server.command.is_some() {
            "shared local"
        } else {
            "HTTP"
        };
        let status = if server.enabled {
            "enabled"
        } else {
            "disabled"
        };
        summary.push_str(&format!("  {name} · {transport} · {status}\n"));
    }
    summary.trim_end().to_owned()
}

/// One `tools/call`, wall-clock-capped AND raced against the turn's cancel token, mapping the two
/// non-completion outcomes to TYPED transport errors so the health layer branches on the variant
/// (never a substring): a `Timeout` when the cap elapses, a `Cancelled` when Esc wins. Both leave the
/// caller's pre-set poison marker in place (the request was dispatched, outcome unknown) so later callers see the poisoned connection. `after_reconnect` only tunes the timeout wording.
async fn call_once(
    c: &mut Connection,
    name: &str,
    args: &Value,
    cancel: Option<&crate::core::cancel::TurnCancel>,
    server: &str,
    after_reconnect: bool,
) -> Result<ToolObservation> {
    let timed = tokio::time::timeout(CALL_TIMEOUT, c.call_tool(name, args));
    let outcome = match cancel {
        Some(tok) => tokio::select! {
            biased;
            _ = tok.cancelled() => {
                return Err(anyhow::Error::new(McpTransportError::new(
                    TransportErrorKind::Cancelled,
                    format!("MCP tool '{server}/{name}' cancelled by user"),
                )));
            }
            r = timed => r,
        },
        None => timed.await,
    };
    match outcome {
        Ok(r) => r,
        Err(_) => {
            let where_ = if after_reconnect {
                " after reconnect"
            } else {
                ""
            };
            Err(anyhow::Error::new(McpTransportError::new(
                TransportErrorKind::Timeout,
                format!(
                    "MCP tool '{server}/{name}' timed out{where_} after {}s",
                    CALL_TIMEOUT.as_secs()
                ),
            )))
        }
    }
}

// ───────────────────────────── the dyn Tool wrapper ─────────────────────────────

struct McpTool {
    qualified: String,
    server: String,
    remote_name: String,
    description: String,
    schema: Value,
    destructive: bool,
    search_aliases: Vec<String>,
    conn: Arc<Mutex<Connection>>,
    /// The connection generation this tool's schema was built against. If a reconnect bumps the
    /// live generation AND the re-listed schema hash differs, the tool the model was shown no longer
    /// matches the server — fail this call and rebuild the registry on the next turn rather than
    /// calling a tool whose shape silently changed mid-run.
    built_generation: u64,
    /// The server's canonical tool-schema hash at build time (same value across every tool of a
    /// server). Compared after an in-place reconnect to detect a schema change.
    built_schema_hash: u64,
    config_generation: u64,
}

impl Tool for McpTool {
    fn search_aliases(&self) -> &[String] {
        &self.search_aliases
    }
    fn name(&self) -> &str {
        &self.qualified
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        // Guarantee an object schema (some servers omit `type`); the model needs a valid shape.
        match &self.schema {
            Value::Object(m) if m.contains_key("type") => self.schema.clone(),
            Value::Object(m) => {
                let mut m = m.clone();
                m.insert("type".to_string(), json!("object"));
                Value::Object(m)
            }
            _ => json!({"type": "object", "additionalProperties": true}),
        }
    }
    fn is_destructive(&self) -> bool {
        self.destructive
    }
    fn is_concurrency_safe(&self) -> bool {
        // The shared bridge is valid on spawn_blocking threads, so read-only MCP calls may run
        // concurrently; same-server calls still serialize correctly on the connection's own
        // Arc<Mutex<Connection>>. Destructive-annotated MCP tools stay serial anyway via the
        // `!is_destructive` half of the executor's safety check.
        true
    }
    fn execute(&self, args: &Value) -> Result<String> {
        self.execute_observation(args)
            .map(|observation| observation.text)
    }
    fn may_return_images(&self, _args: &Value) -> bool {
        true
    }
    fn execute_observation(&self, args: &Value) -> Result<ToolObservation> {
        check_startup_effects()?;
        anyhow::ensure!(
            self.config_generation == CONFIG_GENERATION.load(std::sync::atomic::Ordering::Relaxed),
            "MCP configuration changed; discover the server again"
        );
        let conn = self.conn.clone();
        let name = self.remote_name.clone();
        let server = self.server.clone();
        let destructive = self.destructive;
        let built_gen = self.built_generation;
        let built_hash = self.built_schema_hash;
        // Coerce null/absent → {}, but DON'T silently discard a real non-object value (a bare
        // string/array/number means the model called the tool wrong — tell it, don't drop the arg).
        let args = match args {
            Value::Object(_) => args.clone(),
            Value::Null => json!({}),
            _ => bail!(
                "MCP tool '{server}/{name}' expects a JSON object for arguments, got {}",
                short_kind(args)
            ),
        };
        // The shared cancel-aware bridge: Esc aborts a slow MCP call instead of blocking the turn.
        let out = crate::agent::tools::block_for_tool(async move {
            let mut c = conn.lock().await;
            // The turn's cancel token (set on this thread by the sync tool bridge). Racing it INSIDE
            // the body — not only in the outer bridge — lets an Esc mid-call resolve to a typed
            // `Cancelled` error whose poison flag is observed by the deterministic tail, so the cached
            // Manager is invalidated rather than left holding a half-used connection.
            let cancel = crate::core::cancel::current();

            // The call + at-most-one recovery, computed as its own value so the SINGLE tail below can
            // make the invalidation decision deterministically from the connection's final poison
            // state — never from string-matching an error message.
            (async {
                // POISON GATE: a prior transport failure this turn left the connection desynced. A
                // read-only tool may reconnect+replay once (its call has no side effect to double). A
                // destructive tool must NOT auto-reconnect-and-run: the earlier failure's side effect
                // may already have landed on the server, so silently re-running risks a double
                // mutation. Fail clean and let the next user turn rebuild against a fresh connection.
                if c.is_poisoned() {
                    if destructive {
                        bail!(
                            "MCP tool '{server}/{name}' not run: the connection was reset after an \
                             earlier error and this is a state-changing tool — its previous effect may \
                             already have happened, so it is not auto-retried. It will reconnect on \
                             your next message."
                        );
                    }
                    c.reconnect()
                        .await
                        .map_err(|e| e.context(format!("reconnecting to MCP server '{server}' after a transport error")))?;
                    // A failed/timed-out schema verify leaves the connection poisoned (see
                    // `schema_hash_now`), so a stale schema can never be replayed against.
                    let live_hash = c.schema_hash_now().await;
                    if c.generation() <= built_gen || live_hash != Some(built_hash) {
                        // Poison so the deterministic tail invalidates the (now stale) registry even
                        // when the reconnect itself succeeded — the advertised schema no longer matches.
                        c.mark_poisoned();
                        return Err(anyhow::Error::new(McpTransportError::new(
                            TransportErrorKind::SchemaMismatch,
                            format!(
                                "MCP server '{server}' changed its tool schema while reconnecting; \
                                 '{name}' was not replayed. The updated tools will be available on \
                                 your next message."
                            ),
                        )));
                    }
                }

                // Mark BEFORE awaiting transport I/O. If Esc drops this future mid-read, no cleanup
                // code runs; the marker survives and prevents another live McpTool clone from using a
                // desynchronized connection. `raw_call` clears it only after a complete response.
                c.mark_poisoned();
                let first = call_once(&mut c, &name, &args, cancel.as_ref(), &server, false).await;

                // A read-only call that failed on a freshly-poisoned connection (EOF/send/read
                // mid-call) gets ONE reconnect+replay — the read has no side effect to double. A
                // destructive call is NEVER auto-replayed (poison stays set → the next same-server
                // call hits the gate above). If a reconnect reveals a CHANGED schema, don't replay
                // against a tool the model never saw.
                if first.is_err() && !destructive && c.is_poisoned()
                    && !matches!(&c.transport, Transport::Shared(_))
                {
                    if let Err(error) = c.reconnect().await {
                        if error
                            .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
                            .is_some()
                        {
                            return Err(error); // Never erase unproven protected-spawn ownership.
                        }
                        return first;
                    }
                    if c.generation() <= built_gen || c.schema_hash_now().await != Some(built_hash) {
                        // Schema moved / verify failed. `schema_hash_now` holds poison on a failed
                        // verify; force it on a clean-but-changed schema too.
                        c.mark_poisoned();
                        return first; // don't replay against a tool the model never saw
                    }
                    c.mark_poisoned(); // same cancellation-safety invariant for the replay await
                    return call_once(&mut c, &name, &args, cancel.as_ref(), &server, true).await;
                }
                first
            }
            .await)
                .map_err(|error| {
                    if matches!(error.downcast_ref::<broker::BrokerError>(), Some(broker::BrokerError::Unknown(_))) {
                        anyhow::Error::new(super::tools::ToolEffectsUnsettled(
                            super::tools::ToolEffectState::UnknownWorker,
                        )).context(error.to_string())
                    } else {
                        error
                    }
                })
        });
        out
    }
}

// ───────────────────────────── tests (pure, offline) ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn planning_mcp_connect_refuses_before_transport_or_config_discovery() {
        use crate::core::session_control::ExecutionMode;
        let task = crate::agent::todo::TaskContext::private();
        task.control()
            .transition(ExecutionMode::Planning, None, |_| Ok(()))
            .unwrap();
        let ctx = crate::core::exec_ctx::ExecutionContext::default().with_task(task.clone());
        // A malformed transport normally fails only after the admission boundary. Planning must
        // refuse first without reading config, touching the manager, or opening a connection.
        let config: ServerConfig = serde_json::from_value(json!({})).unwrap();
        crate::core::exec_ctx::with_current_future(ctx.clone(), async {
            let error = connect_one("forbidden", &config).await.err().unwrap();
            assert!(error.to_string().contains("automation suppressed"));
        })
        .await;
        task.control()
            .transition(ExecutionMode::Normal, None, |_| Ok(()))
            .unwrap();
        crate::core::exec_ctx::with_current_future(ctx, async {
            assert!(connect_one("stale", &config).await.is_err());
        })
        .await;
    }

    #[test]
    fn tool_call_admission_invalidates_live_owners_but_not_discovery() {
        let parent_task = crate::agent::todo::TaskContext::private();
        let parent =
            crate::core::exec_ctx::ExecutionContext::default().with_task(parent_task.clone());
        let child = parent.with_resource_scope("mcp-child");
        let sibling = parent.with_resource_scope("mcp-sibling");
        let child_task = child.task().unwrap().clone();
        let parent_epoch = parent_task.effect_epoch();
        let child_epoch = child_task.effect_epoch();
        let sibling_epoch = sibling.task().unwrap().effect_epoch();
        crate::core::exec_ctx::with_current(child, || {
            note_tool_call_admission(&rpc_request(1, "initialize", json!({})));
            note_tool_call_admission(&rpc_request(2, "tools/list", json!({})));
            assert_eq!(parent_task.effect_epoch(), parent_epoch);
            assert_eq!(child_task.effect_epoch(), child_epoch);
            // Each transport attempt, including a replay, invalidates before any response exists.
            let call = rpc_request(3, "tools/call", json!({"name": "read", "arguments": {}}));
            note_tool_call_admission(&call);
            note_tool_call_admission(&call);
        });
        assert_eq!(parent_task.effect_epoch(), parent_epoch + 2);
        assert_eq!(child_task.effect_epoch(), child_epoch + 2);
        assert_eq!(sibling.task().unwrap().effect_epoch(), sibling_epoch);
        assert!(child_task.snapshot().checks.is_empty());
    }

    #[test]
    fn an_in_flight_start_never_blocks_but_a_failed_one_does_until_proven() {
        let state = std::sync::Arc::new(crate::agent::process::UnsettledOwnership::new());
        let held: Arc<crate::agent::process::SettlementLifetime<u8>> =
            Arc::new(crate::agent::process::SettlementLifetime::new(1, |_| {
                panic!("must not quarantine")
            }));
        let charge = state.track(&held);
        let drain = held.drain();
        assert!(
            startup_effects_check(&state).is_ok(),
            "a start somebody is still awaiting must not block the session — a slow cold index is \
             not a failure"
        );
        // Startup failed with nobody owning the child: now it blocks, and it keeps blocking while the
        // IO worker is still outstanding even after the tree is proven gone.
        charge.mark_failed();
        assert!(state.is_unsettled());
        held.prove_tree_settled();
        assert!(
            state.is_unsettled(),
            "tree proof alone must not release while an IO drain token is still outstanding"
        );
        drop(drain);
        assert!(
            !state.is_unsettled(),
            "proven release retires the charge — the failed start stops blocking by itself"
        );
        assert!(startup_effects_check(&state).is_ok());
    }

    #[test]
    fn a_released_charge_is_settled_immediately() {
        let state = std::sync::Arc::new(crate::agent::process::UnsettledOwnership::new());
        let live: Arc<crate::agent::process::SettlementLifetime<u8>> =
            Arc::new(crate::agent::process::SettlementLifetime::new(1, |_| {}));
        let charge = state.track(&live);
        charge.release();
        assert!(
            !state.is_unsettled(),
            "a live, verified owner means the startup is settled — nothing may block"
        );
        // The monitor's later proven exit must not decrement a second time for the same child.
        live.prove_tree_settled();
        assert!(!state.is_unsettled());
    }

    #[test]
    fn dropping_an_unresolved_charge_blocks_rather_than_reporting_settlement() {
        let state = std::sync::Arc::new(crate::agent::process::UnsettledOwnership::new());
        let abandoned: Arc<crate::agent::process::SettlementLifetime<u8>> =
            Arc::new(crate::agent::process::SettlementLifetime::new(1, |_| {}));
        {
            // No `release`/`mark_failed`: the path holding the charge went away undecided.
            let _charge = state.track(&abandoned);
        }
        assert!(
            state.is_unsettled(),
            "an undecided charge must read as unowned, never as settled"
        );
        assert!(startup_effects_check(&state).is_err());
    }

    #[test]
    fn quarantined_ownership_never_retires_its_charge() {
        let state = std::sync::Arc::new(crate::agent::process::UnsettledOwnership::new());
        let quarantined: Arc<crate::agent::process::SettlementLifetime<u8>> =
            Arc::new(crate::agent::process::SettlementLifetime::new(1, |_| {}));
        let charge = state.track(&quarantined);
        charge.mark_failed();
        // No tree proof ever arrives: dropping the lifetime hands ownership to quarantine, which is
        // exactly the case that must keep blocking rather than silently declaring settlement.
        drop(quarantined);
        assert!(state.is_unsettled());
        assert!(startup_effects_check(&state).is_err());
    }

    #[test]
    fn one_childs_two_resolution_paths_cannot_cancel_another_childs_charge() {
        let state = std::sync::Arc::new(crate::agent::process::UnsettledOwnership::new());
        let first: Arc<crate::agent::process::SettlementLifetime<u8>> =
            Arc::new(crate::agent::process::SettlementLifetime::new(1, |_| {}));
        let second: Arc<crate::agent::process::SettlementLifetime<u8>> =
            Arc::new(crate::agent::process::SettlementLifetime::new(2, |_| {}));
        let first_charge = state.track(&first);
        let second_charge = state.track(&second);
        first_charge.release();
        second_charge.mark_failed();
        // The first child's live-owner release AND its later proven exit must not decrement twice and
        // silently cancel the second child's outstanding charge.
        first.prove_tree_settled();
        assert!(
            state.is_unsettled(),
            "the second child's failed charge must survive the first child's two resolution paths"
        );
        assert!(startup_effects_check(&state).is_err());
    }

    #[test]
    fn charging_an_already_settled_lifetime_leaves_no_stale_charge() {
        let state = std::sync::Arc::new(crate::agent::process::UnsettledOwnership::new());
        let released: Arc<crate::agent::process::SettlementLifetime<u8>> =
            Arc::new(crate::agent::process::SettlementLifetime::new(1, |_| {}));
        released.prove_tree_settled();
        let charge = state.track(&released);
        assert!(
            !state.is_unsettled(),
            "charging an already-proven lifetime must not leave a stale count behind"
        );
        charge.release();
        assert!(!state.is_unsettled());
    }

    #[test]
    fn a_permanent_charge_refuses_immediately_and_is_never_waited_on() {
        let state = std::sync::Arc::new(crate::agent::process::UnsettledOwnership::new());
        assert!(startup_effects_check(&state).is_ok());
        state.charge_permanent();
        let started = std::time::Instant::now();
        let error = startup_effects_check(&state).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
                .unwrap()
                .0,
            crate::agent::tools::ToolEffectState::UnknownWorker
        );
        assert!(
            started.elapsed() < crate::agent::mcp::STARTUP_SETTLEMENT_GRACE,
            "ownership with no proof path has nothing to wait for — refusing must not burn the grace"
        );
    }

    #[test]
    fn postspawn_startup_failure_requires_physical_settlement_proof() {
        let pre_spawn =
            startup_failure_with_policy(anyhow!("binary/config/admission refused"), false, true);
        assert!(pre_spawn
            .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
            .is_none());
        let compatible =
            startup_failure_with_policy(anyhow!("ordinary handshake failure"), true, false);
        assert!(compatible
            .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
            .is_none());
        let protected_unknown = startup_failure_with_policy(
            anyhow::Error::new(crate::agent::tools::ToolEffectsUnsettled(
                crate::agent::tools::ToolEffectState::UnknownWorker,
            )),
            true,
            false,
        );
        assert!(protected_unknown
            .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
            .is_some());
        // A post-spawn failure is typed UnknownWorker until the child's monitor proves exit — the
        // type is what makes the boundary refuse, and the charge is what makes it stop refusing.
        let post_spawn =
            startup_failure_with_policy(anyhow!("initialize terminal RPC error"), true, true);
        assert_eq!(
            post_spawn
                .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
                .unwrap()
                .0,
            crate::agent::tools::ToolEffectState::UnknownWorker
        );
        let timeout =
            startup_failure_with_policy(anyhow!("admitted handshake observer timeout"), true, true);
        assert!(timeout
            .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
            .is_some());
    }

    #[test]
    fn protected_sidecar_spawn_verified_cleanup_is_an_ordinary_error() {
        let error = crate::core::proctree::ContainedSpawnError::<tokio::process::Child> {
            cause: std::io::Error::other("owned fixture failure"),
            cleanup_verified: true,
            child: None,
            containment: None,
        };
        let failure = classify_local_spawn_failure(error, true, |_| {
            panic!("verified cleanup must release ownership, never quarantine")
        });
        assert!(failure
            .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
            .is_none());
        assert!(failure
            .downcast_ref::<crate::core::proctree::ContainedSpawnError<tokio::process::Child>>()
            .is_some());
    }

    #[test]
    fn protected_sidecar_spawn_unknown_cleanup_retains_whole_error_and_is_typed() {
        let retained = std::sync::Mutex::new(None);
        let error = crate::core::proctree::ContainedSpawnError::<tokio::process::Child> {
            cause: std::io::Error::other("owned unknown cleanup"),
            cleanup_verified: false,
            child: None, // No actual process is needed to test ownership transfer/classification.
            containment: None,
        };
        let failure = classify_local_spawn_failure(error, false, |error| {
            *retained.lock().unwrap() = Some(error);
        })
        .context("owned fixture sidecar");
        let uncertainty = failure
            .downcast_ref::<crate::agent::tools::ToolEffectsUnsettled>()
            .unwrap();
        assert_eq!(
            uncertainty.0,
            crate::agent::tools::ToolEffectState::UnknownWorker
        );
        let retained = retained.lock().unwrap().take().unwrap();
        assert!(!retained.cleanup_verified());
        assert_eq!(retained.cause.to_string(), "owned unknown cleanup");
    }

    #[test]
    fn only_matching_terminal_rpc_response_settles_remote_operation() {
        assert!(is_terminal_response_to(&json!({"id": 7, "result": {}}), 7));
        assert!(is_terminal_response_to(
            &json!({"id": 7, "error": {"code": -1}}),
            7
        ));
        assert!(!is_terminal_response_to(&json!({"id": 8, "result": {}}), 7));
        assert!(!is_terminal_response_to(
            &json!({"id": 7, "method": "progress"}),
            7
        ));
        assert!(!is_terminal_response_to(
            &json!({"method": "notifications/cancelled"}),
            7
        ));
    }

    #[test]
    fn slug_normalizes_to_safe_charset() {
        assert_eq!(slug("File System"), "file_system");
        assert_eq!(slug("git-tools"), "git_tools");
        assert_eq!(slug("Weird@@Name!!"), "weird__name"); // inner non-alnum → _, trimmed ends
        assert_eq!(
            qualified_name("My Server", "read-file"),
            "mcp_my_server_read_file"
        );
        // Non-ASCII / punctuation-only names must NOT collapse to "" (the collision bug): each gets a
        // short stable hash so distinct names stay distinguishable.
        assert!(slug("検索").starts_with('x') && slug("検索").len() > 1);
        assert_ne!(
            slug("検索"),
            slug("コード"),
            "distinct non-ASCII names stay distinct"
        );
        assert!(slug("--").starts_with('x'));
    }

    #[test]
    fn config_parses_both_transports_and_filters() {
        let raw = r#"{
          "mcpServers": {
            "fs":   {"command": "npx", "args": ["-y", "server-fs"], "include": ["read_file"]},
            "rem":  {"url": "https://x/mcp", "headers": {"Authorization": "Bearer t"}, "exclude": ["danger"]},
            "off":  {"command": "x", "enabled": false}
          }
        }"#;
        let cfg: McpConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.servers.len(), 3);
        let fs = &cfg.servers["fs"];
        assert_eq!(fs.command.as_deref(), Some("npx"));
        assert!(fs.enabled, "enabled defaults true");
        assert!(fs.allows("read_file"));
        assert!(
            !fs.allows("write_file"),
            "include-list excludes everything else"
        );
        let rem = &cfg.servers["rem"];
        assert_eq!(rem.url.as_deref(), Some("https://x/mcp"));
        assert!(rem.allows("anything"));
        assert!(!rem.allows("danger"), "exclude drops it");
        assert!(!cfg.servers["off"].enabled);
    }

    #[test]
    fn config_parses_defer_pins_and_the_auto_budget() {
        let raw = r#"{
          "deferAutoTokens": 9000,
          "mcpServers": {
            "big":   {"command": "x", "defer": true},
            "small": {"command": "y", "defer": false},
            "auto":  {"command": "z"}
          }
        }"#;
        let cfg: McpConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.defer_auto_tokens, Some(9000));
        assert_eq!(cfg.servers["big"].defer, Some(true));
        assert_eq!(cfg.servers["small"].defer, Some(false));
        assert_eq!(cfg.servers["auto"].defer, None, "absent = auto");
        // The snake_case alias parses too (hand-written configs).
        let alias: McpConfig =
            serde_json::from_str(r#"{"defer_auto_tokens": 0, "mcpServers": {}}"#).unwrap();
        assert_eq!(alias.defer_auto_tokens, Some(0));
    }

    #[test]
    fn plan_deferral_pins_win_and_auto_defers_largest_first() {
        let rows = |v: &[(&str, usize, Option<bool>)]| -> Vec<(String, usize, Option<bool>)> {
            v.iter().map(|(n, e, p)| (n.to_string(), *e, *p)).collect()
        };

        // Under budget: nothing auto-defers.
        let plan = plan_deferral(&rows(&[("a", 1000, None), ("b", 2000, None)]), 4000);
        assert!(plan.is_empty());

        // Over budget: the LARGEST unpinned server goes first, and deferral stops as soon as the
        // advertised remainder fits — the small server stays visible.
        let plan = plan_deferral(&rows(&[("small", 500, None), ("big", 30_000, None)]), 4000);
        assert!(plan.contains("big"));
        assert!(!plan.contains("small"), "small stays advertised: {plan:?}");

        // A `defer: false` pin keeps even a huge server on the request; the budget then can only
        // shed the unpinned one.
        let plan = plan_deferral(
            &rows(&[("huge", 30_000, Some(false)), ("mid", 6000, None)]),
            4000,
        );
        assert!(
            !plan.contains("huge"),
            "pinned-visible wins over the budget"
        );
        assert!(plan.contains("mid"));

        // A `defer: true` pin defers a tiny server even when the total fits.
        let plan = plan_deferral(&rows(&[("tiny", 100, Some(true)), ("b", 200, None)]), 4000);
        assert!(plan.contains("tiny"));
        assert!(!plan.contains("b"));

        // Threshold 0 = auto OFF: pins only, however big the surface.
        let plan = plan_deferral(
            &rows(&[("big", 50_000, None), ("pinned", 10, Some(true))]),
            0,
        );
        assert!(!plan.contains("big"));
        assert!(plan.contains("pinned"));

        // Equal sizes: ties break by name, deterministically.
        let plan = plan_deferral(&rows(&[("bb", 3000, None), ("aa", 3000, None)]), 4000);
        assert_eq!(plan.iter().collect::<Vec<_>>(), vec!["aa"]);
    }

    #[test]
    fn project_mcp_merges_only_when_trusted() {
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("aizen-mcp-home-{}", std::process::id()));
        let proj = std::env::temp_dir().join(format!("aizen-mcp-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&proj);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(proj.join(".aizen")).unwrap();
        std::env::set_var("AIZEN_HOME", &home);
        std::env::set_var("AIZEN_PROJECT_ROOT", &proj);

        std::fs::write(
            home.join("mcp.json"),
            r#"{"mcpServers":{"h":{"command":"home"}}}"#,
        )
        .unwrap();
        std::fs::write(
            proj.join(".aizen").join("mcp.json"),
            r#"{"mcpServers":{"p":{"command":"proj"},"h":{"command":"proj-override"}}}"#,
        )
        .unwrap();

        // Untrusted: HOME only; the project servers await a decision.
        let c = load_config().unwrap().unwrap();
        assert_eq!(c.servers.len(), 1, "untrusted → project servers not loaded");
        assert_eq!(c.servers["h"].command.as_deref(), Some("home"));
        assert_eq!(
            project_trust_prompt(),
            Some(2),
            "untrusted, non-dismissed → prompt for 2 servers"
        );

        // Trust: merged, project wins on the colliding key.
        trust_project().unwrap();
        let c = load_config().unwrap().unwrap();
        assert_eq!(c.servers.len(), 2, "trusted → project merged");
        assert_eq!(
            c.servers["h"].command.as_deref(),
            Some("proj-override"),
            "project wins on collision"
        );
        assert!(c.servers.contains_key("p"));
        assert_eq!(project_trust_prompt(), None, "trusted → no prompt");

        let _ = untrust_project();
        std::env::remove_var("AIZEN_HOME");
        std::env::remove_var("AIZEN_PROJECT_ROOT");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&proj);
    }

    #[test]
    fn rpc_result_surfaces_error() {
        let ok = json!({"jsonrpc":"2.0","id":1,"result":{"a":1}});
        assert_eq!(rpc_result(ok).unwrap(), json!({"a":1}));
        let err = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"no method"}});
        let e = rpc_result(err).unwrap_err().to_string();
        assert!(e.contains("-32601") && e.contains("no method"), "got: {e}");
    }

    #[test]
    fn is_response_to_matches_id_only() {
        assert!(is_response_to(&json!({"id": 7, "result": {}}), 7));
        assert!(!is_response_to(&json!({"id": 8, "result": {}}), 7));
        assert!(!is_response_to(&json!({"method": "notifications/x"}), 7)); // notification, no id
    }

    #[test]
    fn tools_list_changed_is_deferred_until_fresh_turn() {
        TOOLS_DIRTY.store(false, std::sync::atomic::Ordering::Relaxed);
        observe_server_message(
            &json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
        );
        assert!(TOOLS_DIRTY.load(std::sync::atomic::Ordering::Relaxed));
        // A plain notification cannot mutate the live manager/tool registry in place; only the
        // explicit fresh-turn hook consumes it.
        prepare_fresh_turn();
        assert!(!TOOLS_DIRTY.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn schema_hash_is_order_independent_and_tracks_safety() {
        let ro = ToolMeta {
            name: "x".into(),
            description: String::new(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            search_aliases: Vec::new(),
        };
        let rw = ToolMeta {
            name: "y".into(),
            read_only: false,
            ..ro.clone()
        };
        assert_eq!(
            schema_hash(&[ro.clone(), rw.clone()]),
            schema_hash(&[rw.clone(), ro.clone()])
        );
        let changed = ToolMeta {
            read_only: false,
            ..ro.clone()
        };
        assert_ne!(
            schema_hash(&[ro]),
            schema_hash(&[changed]),
            "read-only hint is part of the pin"
        );
    }

    #[test]
    fn sse_parser_handles_events_and_split_chunks() {
        // Two events; the second answers id=3. Also fed split across a chunk boundary mid-line to
        // prove the parser reassembles partial lines (the streaming-transport invariant).
        let mut p = SseParser::default();
        let part1 = "event: message\n\
                     data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\
                     \n\
                     event: message\n\
                     data: {\"jsonrpc\":\"2.0\",\"id\"";
        let part2 = ":3,\"result\":{\"ok\":true}}\n\n";
        let mut found = Vec::new();
        found.extend(p.push(part1));
        found.extend(p.push(part2));
        let hit = found
            .iter()
            .find(|v| is_response_to(v, 3))
            .expect("should find id=3");
        assert_eq!(hit["result"]["ok"], json!(true));
        assert!(!found.iter().any(|v| is_response_to(v, 99)));
    }

    #[test]
    fn sse_parser_accumulates_multiline_data() {
        // A single event whose `data:` payload spans multiple lines (SSE concatenates with \n).
        let mut p = SseParser::default();
        let body = "data: {\"jsonrpc\":\"2.0\",\n\
                    data: \"id\":7,\"result\":{}}\n\n";
        let evs = p.push(body);
        assert!(
            evs.iter().any(|v| is_response_to(v, 7)),
            "multi-line data event must parse"
        );
    }

    #[test]
    fn qualified_name_caps_at_provider_limit() {
        // A normal name passes through.
        assert_eq!(qualified_name("fs", "read_file"), "mcp_fs_read_file");
        // An over-long server+tool is capped to 64 chars (provider grammar) with a hash suffix, and
        // two distinct long names stay distinct.
        let a = qualified_name(&"x".repeat(60), &"read".repeat(20));
        let b = qualified_name(&"x".repeat(60), &"write".repeat(20));
        assert!(a.len() <= 64 && b.len() <= 64, "must fit the 64-char cap");
        assert!(a.starts_with("mcp_"));
        assert_ne!(a, b, "distinct long names must not collapse to the same id");
    }

    #[test]
    fn observations_forward_validated_images_and_bound_image_only_errors() {
        use crate::core::tool_media::{base64_encode, encode_rgba_png};
        let bytes = encode_rgba_png(&[1, 2, 3, 255], 1, 1).unwrap();
        let data = base64_encode(&bytes);
        let result = json!({"content":[{"type":"text","text":"screenshot"},
            {"type":"image","mimeType":"image/png","data":data}]});
        let observation = observation_from_result(&result, "server", "capture").unwrap();
        assert_eq!(observation.images.len(), 1);
        assert_eq!(observation.images[0].bytes().unwrap(), bytes);
        assert!(!observation.text.contains(&data));
        let image_error = json!({"isError":true,"content":[{"type":"image","mimeType":"image/png","data":data.repeat(100)}]});
        let error = observation_from_result(&image_error, "server", "capture")
            .unwrap_err()
            .to_string();
        assert!(error.len() < 100);
        assert!(!error.contains("base64"));
        assert!(!error.contains(&data));
        let invalid = json!({"content":[{"type":"image","mimeType":"image/jpeg","data":data}]});
        let rejected = observation_from_result(&invalid, "server", "capture").unwrap();
        assert!(rejected.images.is_empty());
        assert!(rejected.text.contains("MIME"));
        let structured_error =
            json!({"isError":true,"structuredContent":{"data":data,"diagnostic":"bad"}});
        let error = observation_from_result(&structured_error, "server", "capture")
            .unwrap_err()
            .to_string();
        assert!(!error.contains(&data));
        assert!(error.contains("diagnostic"));
    }

    #[test]
    fn render_content_prefers_structured_when_no_content() {
        let r = json!({"structuredContent": {"answer": 42}});
        let out = render_content(&r);
        assert!(
            out.contains("\"answer\""),
            "structuredContent should be surfaced: {out}"
        );
    }

    #[test]
    fn render_content_concatenates_text_and_marks_other() {
        let r = json!({"content": [
            {"type": "text", "text": "line one"},
            {"type": "text", "text": "line two"},
            {"type": "image", "data": "..."}
        ]});
        let out = render_content(&r);
        assert_eq!(out, "line one\nline two\n[image content omitted]");
    }

    #[test]
    fn tool_meta_reads_readonly_hint_and_schema_passthrough() {
        let t = json!({
            "name": "list_dir",
            "description": "list a directory",
            "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}},
            "annotations": {"readOnlyHint": true}
        });
        let m = ToolMeta::from_value(&t).unwrap();
        assert_eq!(m.name, "list_dir");
        assert!(m.read_only);
        assert_eq!(
            m.input_schema["properties"]["path"]["type"],
            json!("string")
        );

        // No annotations → destructive-by-default (read_only=false).
        let t2 = json!({"name": "rm", "description": "delete"});
        let m2 = ToolMeta::from_value(&t2).unwrap();
        assert!(!m2.read_only);
        assert!(
            m2.input_schema["type"] == json!("object"),
            "defaults to object schema"
        );
    }

    #[test]
    fn redact_masks_known_secrets_and_generic_credentials() {
        // Layer 1: a known literal value is masked wherever it appears (stderr line, URL, body).
        let secret = "sk-supersecrettoken123456";
        let line = format!("child crashed: API_KEY={secret} at startup");
        let out = redact_secrets(&line, &[secret.to_string()]);
        assert!(
            !out.contains(secret),
            "known secret must not survive: {out}"
        );
        assert!(
            out.contains(REDACTED),
            "redaction sentinel must fire: {out}"
        );

        // Layer 2 (generic, no `known` list): Bearer / Basic auth values.
        let bearer = redact_generic("Authorization: Bearer abc.def.ghij tail");
        assert!(
            !bearer.contains("abc.def.ghij"),
            "bearer token leaked: {bearer}"
        );
        assert!(
            bearer.contains("Bearer") && bearer.contains("tail"),
            "kept scheme + trailing: {bearer}"
        );
        let basic = redact_generic("hdr Basic dXNlcjpwYXNz,next");
        assert!(
            !basic.contains("dXNlcjpwYXNz"),
            "basic cred leaked: {basic}"
        );

        // Layer 2: secret query parameters, value swallowed to the next delimiter.
        let q = redact_generic("GET https://h/mcp?access_token=zzz999secret&page=2#frag");
        assert!(!q.contains("zzz999secret"), "query token leaked: {q}");
        assert!(
            q.contains("page=2") && q.contains("#frag"),
            "non-secret params kept: {q}"
        );

        // Guard: a short `known` value is NOT blanket-replaced (would shred unrelated text).
        let short = redact_secrets("the letter a appears here", &["a".to_string()]);
        assert_eq!(
            short, "the letter a appears here",
            "short secrets must not be masked"
        );
    }

    #[test]
    fn transport_error_kinds_drive_poison_decision() {
        // Every framing/ambiguity failure poisons; only the clean auth marker does not.
        for kind in [
            TransportErrorKind::ConnectionClosed,
            TransportErrorKind::SendFailed,
            TransportErrorKind::ReadFailed,
            TransportErrorKind::SseTruncated,
            TransportErrorKind::Timeout,
            TransportErrorKind::Cancelled,
            TransportErrorKind::SchemaMismatch,
            TransportErrorKind::AmbiguousResult,
        ] {
            assert!(kind.poisons(), "{kind:?} must poison the connection");
        }
        assert!(
            !TransportErrorKind::AuthExpired.poisons(),
            "clean auth marker must not poison"
        );

        // classify_transport_error branches on the TYPE, never a substring.
        let te = anyhow::Error::new(McpTransportError::new(
            TransportErrorKind::ConnectionClosed,
            "EOF",
        ));
        assert_eq!(
            classify_transport_error(&te),
            TransportErrorKind::ConnectionClosed
        );
        assert!(err_poisons(&te));

        // The recoverable auth/session markers classify as AuthExpired (clean, no poison).
        for e in [
            anyhow::Error::new(Unauthorized),
            anyhow::Error::new(SessionExpired),
            anyhow::Error::new(NeedsAuth { key: "x".into() }),
        ] {
            assert_eq!(
                classify_transport_error(&e),
                TransportErrorKind::AuthExpired
            );
            assert!(!err_poisons(&e), "auth marker must not poison");
        }

        // An UNKNOWN error after a dispatched request is treated as ambiguous → poison (safe default).
        let unknown = anyhow!("something odd happened");
        assert_eq!(
            classify_transport_error(&unknown),
            TransportErrorKind::AmbiguousResult
        );
        assert!(err_poisons(&unknown));
    }

    #[test]
    fn transport_error_detail_is_redacted_at_construction() {
        // A caller that forgets to redact still can't leak a Bearer through the typed detail.
        let e = McpTransportError::new(
            TransportErrorKind::ReadFailed,
            "POST failed: Bearer leaky.token.here",
        );
        assert!(
            !e.detail.contains("leaky.token.here"),
            "detail must be redacted: {}",
            e.detail
        );
    }

    #[test]
    fn server_secrets_collects_header_env_and_token_material() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer header-tok-abcdef".to_string(),
        );
        headers.insert("X-Api-Key".to_string(), "xapikey-value-123".to_string());
        let mut env = BTreeMap::new();
        env.insert("TOKEN".to_string(), "env-secret-value-9".to_string());
        let cfg = ServerConfig {
            command: Some("x".into()),
            args: vec![],
            env,
            url: None,
            headers,
            enabled: true,
            include: vec![],
            exclude: vec![],
            defer: None,
            remote_read_only_tools: Vec::new(),
            auth: None,
            oauth: None,
        };
        let tok = crate::agent::mcp_oauth::TokenSet {
            access_token: "access-tok-secret".into(),
            refresh_token: Some("refresh-tok-secret".into()),
            expires_at: None,
            token_endpoint: "https://h/token".into(),
            client_id: "cid".into(),
            client_secret: Some("client-sec-secret".into()),
            scope: None,
            resource: None,
        };
        let secrets = server_secrets(&cfg, Some(&tok));
        // Whole header value AND the bare token part (scheme stripped) are both listed.
        assert!(secrets.iter().any(|s| s == "Bearer header-tok-abcdef"));
        assert!(
            secrets.iter().any(|s| s == "header-tok-abcdef"),
            "bare bearer token must be masked too"
        );
        assert!(secrets.iter().any(|s| s == "xapikey-value-123"));
        assert!(secrets.iter().any(|s| s == "env-secret-value-9"));
        assert!(secrets.iter().any(|s| s == "access-tok-secret"));
        assert!(secrets.iter().any(|s| s == "refresh-tok-secret"));
        assert!(secrets.iter().any(|s| s == "client-sec-secret"));
    }

    #[test]
    fn load_config_absent_is_none() {
        // `unwrap()` here made this test a casualty of any OTHER test that panicked while holding the
        // lock: the mutex is poisoned, so this one reported PoisonError instead of its own result.
        // Every other holder already recovers; this was the last one that didn't.
        let _g = crate::core::config::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("aizen-mcp-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let _env = crate::core::config::EnvGuard::set([("AIZEN_HOME", &tmp)]);
        // No mcp.json in this fresh home.
        let _ = std::fs::remove_file(config_path());
        assert!(load_config().unwrap().is_none());
    }
}
