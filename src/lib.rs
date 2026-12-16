#![recursion_limit = "512"]

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path as AxumPath, Query, State};
use axum::http::header;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use tokio::sync::broadcast;

/// Parse an opencode password file: a JSON object with a non-empty
/// `"password"` string, or a raw (trimmed) password. JSON objects
/// without a usable password yield `None` (no raw fallback).
pub fn parse_opencode_password(content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed).ok()?;
        let password = value.get("password")?.as_str()?;
        if password.is_empty() {
            None
        } else {
            Some(password.to_owned())
        }
    } else {
        Some(trimmed.to_owned())
    }
}

#[derive(RustEmbed)]
#[folder = "static"]
struct Assets;

fn serve_asset(name: &str, content_type: &'static str) -> axum::response::Response {
    use axum::http::header;
    match Assets::get(name) {
        Some(file) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
            ],
            file.data.into_owned(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_index() -> axum::response::Response {
    serve_asset("index.html", "text/html; charset=utf-8")
}

async fn serve_app_js() -> axum::response::Response {
    serve_asset("app.js", "text/javascript; charset=utf-8")
}

async fn serve_style_css() -> axum::response::Response {
    serve_asset("style.css", "text/css; charset=utf-8")
}

pub struct Config {
    pub database_url: String,
    pub opencode_url: String,
    pub opencode_password: Option<String>,
    pub project_roots: Vec<PathBuf>,
    pub cookie_secure: bool,
    pub coordinator_enabled: bool,
    pub coordinator_interval_secs: u64,
    pub acceptance_timeout_secs: u64,
    /// Short grace period for a pending-acceptance session that is not
    /// active and has produced no assistant output: it is surfaced as
    /// Blocked after this many seconds instead of waiting for the full
    /// `acceptance_timeout_secs`.
    pub acceptance_grace_secs: u64,
    /// Coordinator-chat reply capture *idle* timeout: resets whenever
    /// the upstream turn makes progress (new steps, tool completions,
    /// streamed parts), with an overall capture cap of 10x this value.
    /// Expiry (no progress, or past the cap) persists the partial reply
    /// with a `capture_timeout` chip for background reconciliation.
    pub chat_reply_timeout_secs: u64,
    /// Fallback landing test gate (env `LANDING_TEST_COMMAND`), used
    /// only when a project's AGENTS.md `## Landing` section lists no
    /// `test-command:` at all. AGENTS.md instructions are the source
    /// of truth for landing; there is no per-project board-side
    /// landing configuration.
    pub landing_test_command: String,
    /// Maximum time an AI review session may take before the review is
    /// marked failed/needs-human (env `REVIEW_TIMEOUT_SECS`, default 300).
    pub review_timeout_secs: u64,
    /// Poll interval while waiting for an AI reviewer reply (env
    /// `REVIEW_POLL_INTERVAL_MS`, default 200).
    pub review_poll_interval_ms: u64,
}

impl Config {
    pub fn for_test(database_url: &str) -> Self {
        Self {
            database_url: database_url.to_owned(),
            opencode_url: "http://127.0.0.1:49374".to_owned(),
            opencode_password: None,
            project_roots: Vec::new(),
            cookie_secure: false,
            coordinator_enabled: false,
            coordinator_interval_secs: 30,
            acceptance_timeout_secs: 900,
            acceptance_grace_secs: 60,
            chat_reply_timeout_secs: 60,
            landing_test_command: "true".to_owned(),
            review_timeout_secs: 300,
            review_poll_interval_ms: 200,
        }
    }
}

#[derive(Clone)]
struct AppState {
    pool: SqlitePool,
    cookie_secure: bool,
    project_roots: Vec<PathBuf>,
    oc_client: reqwest::Client,
    /// Long-lived streaming client for the upstream `/api/event` SSE relay.
    /// It must NOT set a total request timeout: reqwest's `.timeout` also
    /// covers reading the response body, which would abort a healthy SSE
    /// stream every 15s. Header waits and stream idle gaps are bounded
    /// separately in `relay_opencode_events`.
    oc_event_client: reqwest::Client,
    opencode_url: String,
    opencode_password: Option<String>,
    coordinator_enabled: bool,
    coordinator_interval_secs: u64,
    acceptance_timeout_secs: u64,
    acceptance_grace_secs: u64,
    chat_reply_timeout_secs: u64,
    board_url: String,
    tx: broadcast::Sender<String>,
    landing_test_command: String,
    landing_lock: Arc<tokio::sync::Mutex<()>>,
    review_timeout_secs: u64,
    review_poll_interval_ms: u64,
}

fn publish_json(state: &AppState, payload: Value) {
    let _ = state.tx.send(payload.to_string());
}

fn publish_board_changed(state: &AppState, project_id: &str, card_id: Option<&str>) {
    publish_json(
        state,
        json!({
            "type": "board_changed",
            "project_id": project_id,
            "card_id": card_id,
        }),
    );
}

fn extract_session_id_from_value(value: &Value) -> Option<String> {
    for obj in [Some(value), value.get("data"), value.get("properties")]
        .into_iter()
        .flatten()
    {
        for key in ["sessionID", "sessionId", "session_id"] {
            if let Some(sid) = obj.get(key).and_then(Value::as_str) {
                if !sid.is_empty() {
                    return Some(sid.to_owned());
                }
            }
        }
    }
    None
}

/// The JSON payload of an upstream SSE `data:` line, if any.
fn sse_event_value(line: &str) -> Option<Value> {
    let payload = line.trim().strip_prefix("data:")?.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return None;
    }
    serde_json::from_str(payload).ok()
}

/// Session id for the legacy `session_update` message, preserving the
/// original "session-ish" gate (any event carrying a non-empty id qualifies).
fn session_id_for_event_value(value: &Value) -> Option<String> {
    let sid = extract_session_id_from_value(value)?;
    let event_type = event_type_of(value);
    let sessionish =
        event_type.starts_with("session.") || event_type == "permission.asked" || !sid.is_empty();
    sessionish.then_some(sid)
}

/// First non-empty string field named by `keys` on `value`, its `data` or its
/// `properties` object (real OpenCode payload shapes vary).
fn lookup_event_string(value: &Value, keys: &[&str]) -> Option<String> {
    for obj in [Some(value), value.get("data"), value.get("properties")]
        .into_iter()
        .flatten()
    {
        for key in keys {
            if let Some(text) = obj.get(*key).and_then(Value::as_str) {
                if !text.is_empty() {
                    return Some(text.to_owned());
                }
            }
        }
    }
    None
}

/// The full part of an upstream event, under `part`, `data.part` or
/// `properties.part`.
fn event_part(value: &Value) -> Option<&Value> {
    value
        .get("part")
        .or_else(|| value.get("data").and_then(|data| data.get("part")))
        .or_else(|| value.get("properties").and_then(|props| props.get("part")))
}

fn event_type_of(value: &Value) -> &str {
    value
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| data.get("type"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
}

/// Normalize a raw version into something with a useful ordering: numeric
/// strings become numbers, everything else is compared by value (equal means
/// duplicate).
fn version_value(raw: &Value) -> Value {
    match raw {
        Value::String(text) => text
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or_else(|| raw.clone()),
        _ => raw.clone(),
    }
}

/// A part's version: `time.updated`, else `state.time.end`, else
/// `state.time.start`, else its serialized content.
fn part_version(part: &Value) -> Value {
    let state_time = part.get("state").and_then(|state| state.get("time"));
    let raw = [
        part.get("time").and_then(|time| time.get("updated")),
        state_time.and_then(|time| time.get("end")),
        state_time.and_then(|time| time.get("start")),
    ]
    .into_iter()
    .flatten()
    .next();
    match raw {
        Some(raw) => version_value(raw),
        None => Value::String(serde_json::to_string(part).unwrap_or_default()),
    }
}

fn version_is_newer(previous: &Value, next: &Value) -> bool {
    match (previous.as_f64(), next.as_f64()) {
        (Some(previous), Some(next)) => next > previous,
        _ => previous != next,
    }
}

/// Derived per-part status for the board WS.
fn status_of_event(
    value: &Value,
    part: Option<&Value>,
    event_type: &str,
    part_type: Option<&str>,
) -> Option<&'static str> {
    match event_type {
        "permission.asked" => return Some("waiting-permission"),
        // OpenCode v2 execution lifecycle replaces legacy session.idle/status.
        "session.idle" | "session.execution.succeeded" | "session.execution.failed"
        | "session.execution.interrupted" => return Some("idle"),
        "session.step.failed" | "session.step.error" => return Some("step-error"),
        "session.execution.started" | "session.step.started" | "session.step.ended"
        | "session.step.first-token" | "session.step.streamed" => {
            return Some("running");
        }
        "session.tool.input.started" | "session.tool.input.delta" | "session.tool.input.ended" => {
            return Some("tool-pending");
        }
        "session.tool.called" | "session.tool.progress" | "session.tool.durable" => {
            return Some("tool-running");
        }
        "session.tool.success" => return Some("tool-completed"),
        "session.tool.failed" => return Some("tool-error"),
        "session.text.started" | "session.text.delta" | "session.text.ended" => {
            return Some("responding");
        }
        "session.reasoning.started" | "session.reasoning.delta" | "session.reasoning.ended" => {
            return Some("thinking");
        }
        "session.status" => {
            let status = [Some(value), value.get("data"), value.get("properties")]
                .into_iter()
                .flatten()
                .find_map(|obj| obj.get("status"));
            let busy = status.and_then(Value::as_str) == Some("busy")
                || status
                    .and_then(|status| status.get("type"))
                    .and_then(Value::as_str)
                    == Some("busy");
            return busy.then_some("running");
        }
        _ => {}
    }
    if event_type.contains("question") {
        return Some("waiting-answer");
    }
    if part_type == Some("tool") {
        let tool_status = part
            .and_then(|part| part.get("state"))
            .and_then(|state| state.get("status"))
            .and_then(Value::as_str);
        return match tool_status {
            Some("pending") => Some("tool-pending"),
            Some("running") => Some("tool-running"),
            Some("completed") => Some("tool-completed"),
            Some("error") => Some("tool-error"),
            _ => None,
        };
    }
    match part_type {
        Some("reasoning") => Some("thinking"),
        Some("text") => Some("responding"),
        _ => None,
    }
}

/// First field named by `keys` in a v2 event payload: the `data` object of
/// the `{id,type,created,data}` envelope first, then `properties`, then the
/// flat top level (tolerant of unwrapped producers).
fn v2_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for obj in [value.get("data"), value.get("properties"), Some(value)]
        .into_iter()
        .flatten()
    {
        for key in keys {
            if let Some(field) = obj.get(*key) {
                return Some(field);
            }
        }
    }
    None
}

fn v2_string(value: &Value, keys: &[&str]) -> Option<String> {
    v2_field(value, keys)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn v2_ordinal(value: &Value) -> Option<u64> {
    let field = v2_field(value, &["ordinal"])?;
    field
        .as_u64()
        .or_else(|| field.as_str().and_then(|text| text.parse().ok()))
}

/// The tool id of a v2 tool event. In the enveloped wire shape it lives in
/// `data.id`; the envelope's own `id` (an event id) must never be used, so
/// when a `data` object exists only that is consulted.
fn v2_tool_id(value: &Value) -> Option<String> {
    if let Some(data) = value.get("data").filter(|data| data.is_object()) {
        return data
            .get("id")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
    }
    v2_string(value, &["toolID", "toolId", "tool_id", "id"])
}

/// Joined text of a v2 tool content array (`[{type:"text",text:...}, ...]`).
fn tool_content_text(content: &Value) -> String {
    match content.as_array() {
        Some(items) => items
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("content").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None => content.as_str().unwrap_or_default().to_owned(),
    }
}

/// Per-tool bookkeeping kept across v2 events of one SSE connection, so
/// later tool events (which omit the name/input) synthesize complete parts.
#[derive(Default)]
struct V2ToolInfo {
    name: Option<String>,
    input: Option<Value>,
    input_text: String,
}

/// Normalizes upstream OpenCode SSE events into per-part board WS messages,
/// with a per-connection epoch, per-session sequence numbers and
/// duplicate/stale part suppression.
struct StreamEventNormalizer {
    epoch: String,
    seq: HashMap<String, u64>,
    versions: HashMap<(String, String, String), Value>,
    tools: HashMap<(String, String, String), V2ToolInfo>,
}

impl StreamEventNormalizer {
    fn new() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            seq: HashMap::new(),
            versions: HashMap::new(),
            tools: HashMap::new(),
        }
    }

    fn observe(&mut self, value: &Value) -> Option<Value> {
        let part = event_part(value);
        let session_id = extract_session_id_from_value(value).or_else(|| {
            part.and_then(|part| {
                lookup_event_string(part, &["sessionID", "sessionId", "session_id"])
            })
        })?;
        let event_type = event_type_of(value).to_owned();
        // OpenCode v2 events (`session.text.delta`, `session.tool.called`, ...)
        // carry no legacy part object: the assistant message is
        // `assistantMessageID`, text/reasoning parts are keyed by kind +
        // `ordinal`, and tool parts by the tool `id` in the event data.
        let v2_kind = match event_type.as_str() {
            t if t.starts_with("session.text.") => Some("text"),
            t if t.starts_with("session.reasoning.") => Some("reasoning"),
            t if t.starts_with("session.tool.") => Some("tool"),
            _ => None,
        };
        let ordinal = v2_ordinal(value);
        let tool_id = (v2_kind == Some("tool")).then(|| v2_tool_id(value)).flatten();
        let tool_name = v2_string(value, &["name", "toolName", "tool_name"]);
        let mut part_id = part
            .and_then(|part| lookup_event_string(part, &["id", "partID", "partId", "part_id"]))
            .or_else(|| lookup_event_string(value, &["partID", "partId", "part_id"]))
            .or_else(|| tool_id.clone());
        if part_id.is_none() {
            if let Some(kind) = v2_kind {
                if kind != "tool" {
                    part_id = Some(format!("{}-{}", kind, ordinal.unwrap_or(0)));
                }
            }
        }
        let message_id = part
            .and_then(|part| lookup_event_string(part, &["messageID", "messageId", "message_id"]))
            .or_else(|| {
                lookup_event_string(
                    value,
                    &["messageID", "messageId", "message_id", "assistantMessageID"],
                )
            })
            .or_else(|| v2_string(value, &["assistantMessageID", "assistantMessageId"]));
        let part_type = part
            .and_then(|part| part.get("type"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| v2_kind.map(str::to_owned));
        let delta = v2_string(value, &["delta"]).or_else(|| lookup_event_string(value, &["delta"]));
        let full_text = v2_string(value, &["text"]);

        // Synthesize a legacy-shaped part for v2 events that carry no part
        // object, so the board reducer/renderer see one stable shape.
        // Delta events stay part-less (the delta is appended by the reducer);
        // started/ended and tool lifecycle events carry a full snapshot.
        let synthesized: Option<Value> = if part.is_none() {
            match (&message_id, &part_id) {
                (Some(mid), Some(pid)) => {
            let tool_key = (
                session_id.clone(),
                mid.clone(),
                pid.clone(),
            );
            match event_type.as_str() {
                "session.text.started" => Some(json!({
                    "id": pid, "messageID": mid, "sessionID": session_id, "type": "text", "text": "",
                })),
                "session.text.ended" => Some(json!({
                    "id": pid, "messageID": mid, "sessionID": session_id, "type": "text",
                    "text": full_text.clone().unwrap_or_default(),
                })),
                "session.reasoning.started" => Some(json!({
                    "id": pid, "messageID": mid, "sessionID": session_id, "type": "reasoning", "text": "",
                })),
                "session.reasoning.ended" => Some(json!({
                    "id": pid, "messageID": mid, "sessionID": session_id, "type": "reasoning",
                    "text": full_text.clone().unwrap_or_default(),
                })),
                "session.tool.input.delta" => {
                    if let Some(delta) = &delta {
                        self.tools.entry(tool_key).or_default().input_text.push_str(delta);
                    }
                    None
                }
                "session.tool.input.started" => {
                    let info = self.tools.entry(tool_key).or_default();
                    if tool_name.is_some() {
                        info.name = tool_name.clone();
                    }
                    let name = info.name.clone().unwrap_or_else(|| "tool".to_owned());
                    Some(json!({
                        "id": pid, "messageID": mid, "sessionID": session_id, "type": "tool",
                        "tool": name, "name": name,
                        "state": { "status": "pending", "input": info.input_text.clone() },
                    }))
                }
                "session.tool.input.ended" => {
                    let info = self.tools.entry(tool_key).or_default();
                    if let Some(text) = &full_text {
                        info.input_text = text.clone();
                    }
                    let name = info.name.clone().unwrap_or_else(|| "tool".to_owned());
                    Some(json!({
                        "id": pid, "messageID": mid, "sessionID": session_id, "type": "tool",
                        "tool": name, "name": name,
                        "state": { "status": "pending", "input": info.input_text.clone() },
                    }))
                }
                "session.tool.called" => {
                    let info = self.tools.entry(tool_key).or_default();
                    if let Some(input) = v2_field(value, &["input"]).cloned() {
                        info.input = Some(input);
                    }
                    if info.input.is_none() && !info.input_text.is_empty() {
                        info.input = Some(Value::String(info.input_text.clone()));
                    }
                    let name = info.name.clone().or_else(|| tool_name.clone()).unwrap_or_else(|| "tool".to_owned());
                    let input = info.input.clone().unwrap_or(Value::Null);
                    Some(json!({
                        "id": pid, "messageID": mid, "sessionID": session_id, "type": "tool",
                        "tool": name, "name": name,
                        "state": { "status": "running", "input": input },
                    }))
                }
                "session.tool.progress" | "session.tool.durable" => {
                    let info = self.tools.entry(tool_key).or_default();
                    let name = info.name.clone().or_else(|| tool_name.clone()).unwrap_or_else(|| "tool".to_owned());
                    let input = info
                        .input
                        .clone()
                        .unwrap_or_else(|| Value::String(info.input_text.clone()));
                    let metadata = v2_field(value, &["metadata", "data"]).cloned().unwrap_or(Value::Null);
                    Some(json!({
                        "id": pid, "messageID": mid, "sessionID": session_id, "type": "tool",
                        "tool": name, "name": name,
                        "state": { "status": "running", "input": input, "metadata": metadata },
                    }))
                }
                "session.tool.success" => {
                    let info = self.tools.entry(tool_key).or_default();
                    let name = info.name.clone().or_else(|| tool_name.clone()).unwrap_or_else(|| "tool".to_owned());
                    let input = info
                        .input
                        .clone()
                        .unwrap_or_else(|| Value::String(info.input_text.clone()));
                    let content = v2_field(value, &["content"]).cloned();
                    let output = content.as_ref().map(tool_content_text).unwrap_or_default();
                    let metadata = v2_field(value, &["metadata"]).cloned();
                    let mut state = json!({ "status": "completed", "input": input, "output": output });
                    if let Some(content) = content {
                        state["content"] = content;
                    }
                    if let Some(metadata) = metadata {
                        state["metadata"] = metadata;
                    }
                    Some(json!({
                        "id": pid, "messageID": mid, "sessionID": session_id, "type": "tool",
                        "tool": name, "name": name, "state": state,
                    }))
                }
                "session.tool.failed" => {
                    let info = self.tools.entry(tool_key).or_default();
                    let name = info.name.clone().or_else(|| tool_name.clone()).unwrap_or_else(|| "tool".to_owned());
                    let input = info
                        .input
                        .clone()
                        .unwrap_or_else(|| Value::String(info.input_text.clone()));
                    let content = v2_field(value, &["content"]).cloned();
                    let output = content.as_ref().map(tool_content_text).unwrap_or_default();
                    let metadata = v2_field(value, &["metadata"]).cloned();
                    let error = v2_field(value, &["error"]).cloned().unwrap_or(Value::Null);
                    let mut state = json!({ "status": "error", "input": input, "output": output, "error": error });
                    if let Some(content) = content {
                        state["content"] = content;
                    }
                    if let Some(metadata) = metadata {
                        state["metadata"] = metadata;
                    }
                    Some(json!({
                        "id": pid, "messageID": mid, "sessionID": session_id, "type": "tool",
                        "tool": name, "name": name, "state": state,
                    }))
                }
                _ => None,
            }
                }
                _ => None,
            }
        } else {
            None
        };
        let effective_part: Option<&Value> = part.or(synthesized.as_ref());

        // Only full part updates carry a version; delta events always emit.
        let version = match (effective_part, &part_id) {
            (Some(part), Some(part_id)) => {
                let version = part_version(part);
                let key = (
                    session_id.clone(),
                    message_id.clone().unwrap_or_default(),
                    part_id.clone(),
                );
                if self
                    .versions
                    .get(&key)
                    .is_some_and(|previous| !version_is_newer(previous, &version))
                {
                    return None;
                }
                self.versions.insert(key, version.clone());
                Some(version)
            }
            _ => None,
        };

        let seq = {
            let next = self.seq.entry(session_id.clone()).or_insert(0);
            *next += 1;
            *next
        };
        let status = status_of_event(value, effective_part, &event_type, part_type.as_deref());

        let mut event = json!({
            "type": "session_event",
            "epoch": self.epoch,
            "seq": seq,
            "session_id": session_id,
            "event_type": event_type,
        });
        if let Some(message_id) = message_id {
            event["message_id"] = Value::String(message_id);
        }
        if let Some(part_id) = part_id {
            event["part_id"] = Value::String(part_id);
        }
        if let Some(part_type) = part_type {
            event["part_type"] = Value::String(part_type);
        }
        if let Some(version) = version {
            event["version"] = version;
        }
        if let Some(part) = effective_part {
            event["part"] = part.clone();
        }
        if let Some(delta) = delta {
            event["delta"] = Value::String(delta);
        }
        if let Some(ordinal) = ordinal {
            event["ordinal"] = Value::Number(ordinal.into());
        }
        if let Some(tool_id) = &tool_id {
            event["tool_id"] = Value::String(tool_id.clone());
        }
        if let Some(tool_name) = &tool_name {
            event["tool_name"] = Value::String(tool_name.clone());
            event["tool"] = Value::String(tool_name.clone());
        }
        if let Some(status) = status {
            event["status"] = Value::String(status.to_owned());
        }
        Some(event)
    }
}

async fn relay_opencode_events(state: AppState) {
    use futures_util::StreamExt as _;
    let url = format!("{}/api/event", state.opencode_url.trim_end_matches('/'));
    let initial_backoff = std::time::Duration::from_secs(1);
    let max_backoff = std::time::Duration::from_secs(5);
    let header_timeout = std::time::Duration::from_secs(15);
    // OpenCode sends an SSE keepalive comment every 15s; only an idle gap
    // longer than 45s means the upstream stream is stalled and should be
    // reconnected (matching OpenCode's own client default).
    let idle_timeout = std::time::Duration::from_secs(45);
    let mut backoff = initial_backoff;
    // Whether a previous upstream connection succeeded: a reconnect starts a
    // new epoch/seq space, so clients must resync instead of waiting for the
    // next event (or the slow fallback poll).
    let mut had_connection = false;
    loop {
        let mut request = state.oc_event_client.get(&url);
        if let Some(password) = &state.opencode_password {
            request = request.basic_auth("opencode", Some(password.as_str()));
        }
        let sent = tokio::time::timeout(header_timeout, request.send()).await;
        match sent {
            Ok(Ok(response)) if response.status().is_success() => {
                if had_connection {
                    publish_json(&state, json!({ "type": "stream_reset" }));
                }
                had_connection = true;
                // A successful connection resets the reconnect backoff so a
                // later drop retries at the initial delay, not the cap.
                backoff = initial_backoff;
                let mut stream = response.bytes_stream();
                // Raw bytes until a full line is available: an HTTP chunk may
                // end in the middle of a multibyte UTF-8 character, which
                // decoding per chunk would corrupt. `\n` never occurs inside
                // a UTF-8 sequence, so splitting on it is safe.
                let mut buffer: Vec<u8> = Vec::new();
                // A fresh epoch (and seq/version state) per upstream
                // connection, so clients can detect a relay reconnect.
                let mut normalizer = StreamEventNormalizer::new();
                loop {
                    let next = tokio::time::timeout(idle_timeout, stream.next()).await;
                    let chunk = match next {
                        Ok(Some(Ok(bytes))) => bytes,
                        Ok(Some(Err(_))) | Ok(None) | Err(_) => break,
                    };
                    buffer.extend_from_slice(&chunk);
                    while let Some(pos) = buffer.iter().position(|byte| *byte == b'\n') {
                        let mut line: Vec<u8> = buffer.drain(..=pos).collect();
                        line.pop();
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        let line = String::from_utf8_lossy(&line);
                        if let Some(payload) = sse_event_value(&line) {
                            // Legacy message first, so existing WS consumers
                            // see the same update before the normalized one.
                            if let Some(sid) = session_id_for_event_value(&payload) {
                                publish_json(
                                    &state,
                                    json!({ "type": "session_update", "session_id": sid }),
                                );
                            }
                            if let Some(event) = normalizer.observe(&payload) {
                                publish_json(&state, event);
                            }
                        }
                    }
                }
            }
            Ok(Ok(_)) | Ok(Err(_)) | Err(_) => {}
        }
        tokio::time::sleep(backoff).await;
        backoff = std::cmp::min(backoff * 2, max_backoff);
    }
}

async fn handle_ws_socket(mut socket: WebSocket, mut rx: broadcast::Receiver<String>) {
    loop {
        tokio::select! {
            recv = rx.recv() => {
                match recv {
                    Ok(message) => {
                        if socket.send(WsMessage::Text(message.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    Some(Ok(WsMessage::Ping(data))) => {
                        if socket.send(WsMessage::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

async fn ws_handler(
    _user: AuthUser,
    State(state): State<AppState>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let rx = state.tx.subscribe();
    ws.on_upgrade(move |socket| handle_ws_socket(socket, rx))
}

fn bad_gateway(message: String) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_GATEWAY, Json(json!({ "error": message })))
}

impl AppState {
    /// Send an authenticated request to the host OpenCode service and decode
    /// its JSON body: non-2xx statuses become a truncated error string (callers
    /// map them to `bad_gateway`), empty bodies become `Value::Null`.
    async fn oc_request(&self, mut request: reqwest::RequestBuilder) -> Result<Value, String> {
        if let Some(password) = &self.opencode_password {
            request = request.basic_auth("opencode", Some(password.as_str()));
        }
        let response = request
            .send()
            .await
            .map_err(|err| format!("opencode request failed: {err}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|err| format!("opencode request failed: {err}"))?;
        if !status.is_success() {
            let truncated: String = text.chars().take(500).collect();
            return Err(format!("opencode {status}: {truncated}"));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|err| format!("opencode returned invalid JSON: {err}"))
    }

    async fn oc_get_value(&self, path: &str) -> Result<Value, String> {
        self.oc_get_value_in_directory(path, None).await
    }

    /// GET an OpenCode API path, optionally scoped to a project directory via
    /// the host's `x-opencode-directory` header. The host API has no query
    /// parameter for this: directory-scoped endpoints (notably `/api/agent`)
    /// read the header, so without it a project's file-defined resources are
    /// invisible.
    async fn oc_get_value_in_directory(
        &self,
        path: &str,
        directory: Option<&str>,
    ) -> Result<Value, String> {
        let mut request = self.oc_client.get(format!("{}{}", self.opencode_url, path));
        if let Some(directory) = directory {
            request = request.header("x-opencode-directory", directory);
        }
        self.oc_request(request).await
    }

    async fn oc_post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let request = self
            .oc_client
            .post(format!("{}{}", self.opencode_url, path))
            .json(body);
        self.oc_request(request).await
    }

    async fn oc_patch(&self, path: &str, body: &Value) -> Result<Value, String> {
        let request = self
            .oc_client
            .patch(format!("{}{}", self.opencode_url, path))
            .json(body);
        self.oc_request(request).await
    }

    async fn oc_delete_value(&self, path: &str) -> Result<Value, String> {
        let request = self
            .oc_client
            .delete(format!("{}{}", self.opencode_url, path));
        self.oc_request(request).await
    }

    async fn oc_get(&self, path: &str) -> Result<Value, (StatusCode, Json<Value>)> {
        self.oc_get_value(path).await.map_err(bad_gateway)
    }

    async fn project_exists(&self, project_id: &str) -> Result<bool, (StatusCode, Json<Value>)> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_one(&self.pool)
            .await
            .map_err(internal_error)?;
        Ok(count > 0)
    }

    /// Canonical project directory, or `None` when the project does not exist.
    async fn project_directory(
        &self,
        project_id: &str,
    ) -> Result<Option<String>, (StatusCode, Json<Value>)> {
        sqlx::query_scalar::<_, String>("SELECT directory FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(internal_error)
    }
}

async fn seed_project_lists(
    pool: &SqlitePool,
    project_id: &str,
    now: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    const SEEDED_LISTS: [(&str, &str); 6] = [
        ("Backlog", "backlog"),
        ("Ready", "ready"),
        ("In Progress", "in_progress"),
        ("Review", "review"),
        ("Done", "done"),
        ("Blocked", "blocked"),
    ];
    for (position, (list_name, kind)) in SEEDED_LISTS.iter().enumerate() {
        sqlx::query(
            "INSERT INTO lists (id, project_id, name, kind, position, created_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(project_id)
        .bind(list_name)
        .bind(kind)
        .bind(position as f64)
        .bind(now)
        .execute(pool)
        .await
        .map_err(internal_error)?;
    }
    Ok(())
}

#[derive(Clone)]
struct ApiTokenScope {
    project_id: String,
    card_id: Option<String>,
    #[allow(dead_code)]
    session_id: Option<String>,
    agent_slug: Option<String>,
}

#[derive(Clone)]
struct AuthUser {
    id: String,
    email: String,
    name: String,
    is_admin: bool,
    token_hash: String,
    api_token: Option<ApiTokenScope>,
}

impl AuthUser {
    fn is_api_token(&self) -> bool {
        self.api_token.is_some()
    }

    /// Hard project-scope enforcement for Bearer API tokens: a token may
    /// only touch its own project. Cookie (user session) auth is
    /// unrestricted, preserving existing behaviour.
    fn require_project_scope(
        &self,
        project_id: &str,
    ) -> Result<(), (StatusCode, Json<Value>)> {
        if let Some(scope) = &self.api_token {
            if scope.project_id != project_id {
                return Err(forbidden());
            }
        }
        Ok(())
    }
}

type Unauthorized = (StatusCode, Json<Value>);

fn unauthorized() -> Unauthorized {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized" })),
    )
}

fn bad_request(message: &str) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message })))
}

fn forbidden() -> (StatusCode, Json<Value>) {
    (StatusCode::FORBIDDEN, Json(json!({ "error": "forbidden" })))
}

fn not_found() -> (StatusCode, Json<Value>) {
    (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" })))
}

fn conflict(message: &str) -> (StatusCode, Json<Value>) {
    (StatusCode::CONFLICT, Json(json!({ "error": message })))
}

/// Extract a Bearer token, if an `Authorization: Bearer ...` header is
/// present at all (even if malformed/empty, so callers can reject it with
/// 401 instead of silently falling back to cookie auth).
fn bearer_token_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let rest = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?;
    Some(rest.trim().to_owned())
}

/// Routes a Bearer API token may use at all. Anything else is rejected
/// with 403 for a *valid* token (authenticated, but not authorised for
/// that surface): tokens are limited to the card/board/comment (+ agent
/// list, for slug resolution) endpoints the `board` CLI needs. In
/// particular there is no delete surface for tokens in v1.
///
/// Agent definitions are file-defined (.opencode/agents/*.md): tokens
/// may list agents and trigger the read-only ingestion sync, but the
/// former create/import routes are 410 stubs and are not allowlisted.
fn api_token_route_allowed(
    method: &axum::http::Method,
    path: &str,
    card_id: Option<&str>,
) -> bool {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if matches!(
        (method.as_str(), segs.as_slice()),
        ("GET", ["api", "projects"])
            | ("GET", ["api", "projects", _, "board"])
            | ("GET", ["api", "projects", _, "agents"])
            | ("POST", ["api", "projects", _, "agents", "sync"])
            | ("POST", ["api", "cards"])
            | ("GET", ["api", "cards", _])
            | ("PATCH", ["api", "cards", _])
            | ("POST", ["api", "cards", _, "checklist", "toggle"])
            | ("POST", ["api", "cards", _, "toggle-checklist-item"])
            | ("GET", ["api", "cards", _, "comments"])
            | ("POST", ["api", "cards", _, "comments"])
            | ("GET", ["api", "cards", _, "attachments"])
            | ("POST", ["api", "cards", _, "attachments"])
            | ("GET", ["api", "cards", _, "attachments", _])
    ) {
        return true;
    }
    let _ = card_id;
    matches!(
        (method.as_str(), segs.as_slice()),
        ("POST", ["api", "projects", _, "agents", "sync"])
    )
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = Unauthorized;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // Bearer API-token auth (used by the `board` CLI) takes precedence
        // when an Authorization: Bearer header is present.
        if let Some(raw_token) = bearer_token_from_headers(&parts.headers) {
            if raw_token.is_empty() {
                return Err(unauthorized());
            }
            let token_hash = sha256_hex(raw_token.as_bytes());
            let now = Utc::now().to_rfc3339();
            let row = sqlx::query(
                "SELECT id, project_id, card_id, session_id, agent_slug, expires_at, revoked_at \
                 FROM api_tokens WHERE token_hash = ?",
            )
            .bind(&token_hash)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| unauthorized())?;
            let Some(row) = row else {
                return Err(unauthorized());
            };
            if row.get::<Option<String>, _>("revoked_at").is_some() {
                return Err(unauthorized());
            }
            let expires_at: String = row.get("expires_at");
            if expires_at <= now {
                return Err(unauthorized());
            }
            if !api_token_route_allowed(
                &parts.method,
                parts.uri.path(),
                row.get::<Option<String>, _>("card_id").as_deref(),
            ) {
                return Err(forbidden());
            }
            let agent_slug: Option<String> = row.get("agent_slug");
            let name = agent_slug
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "agent".to_owned());
            return Ok(AuthUser {
                id: row.get("id"),
                email: String::new(),
                name,
                is_admin: false,
                token_hash,
                api_token: Some(ApiTokenScope {
                    project_id: row.get("project_id"),
                    card_id: row.get("card_id"),
                    session_id: row.get("session_id"),
                    agent_slug,
                }),
            });
        }

        let token = session_token_from_headers(&parts.headers).ok_or_else(unauthorized)?;
        let token_hash = sha256_hex(token.as_bytes());
        let now = Utc::now().to_rfc3339();

        let row = sqlx::query(
            "SELECT u.id, u.email, u.name, u.is_admin, s.expires_at \
             FROM sessions s JOIN users u ON u.id = s.user_id \
             WHERE s.token_hash = ?",
        )
        .bind(&token_hash)
        .fetch_optional(&state.pool)
        .await
        .map_err(|_| unauthorized())?;

        let Some(row) = row else {
            return Err(unauthorized());
        };

        let expires_at: String = row.get("expires_at");
        if expires_at <= now {
            return Err(unauthorized());
        }

        Ok(AuthUser {
            id: row.get("id"),
            email: row.get("email"),
            name: row.get("name"),
            is_admin: row.get::<i64, _>("is_admin") != 0,
            token_hash,
            api_token: None,
        })
    }
}

fn session_token_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    cookie.split(';').find_map(|part| {
        let part = part.trim();
        part.strip_prefix("session=")
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
    })
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes
}

fn hash_password(password: &str) -> anyhow::Result<String> {
    let salt_bytes = random_bytes::<16>();
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|err| anyhow::anyhow!("failed to encode salt: {err}"))?;
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|err| anyhow::anyhow!("failed to hash password: {err}"))?;
    Ok(hash.to_string())
}

fn password_matches(password: &str, stored: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

fn session_cookie(state: &AppState, token: &str) -> HeaderValue {
    let mut value = format!("session={token}; HttpOnly; Path=/; SameSite=Lax; Max-Age=2592000");
    if state.cookie_secure {
        value.push_str("; Secure");
    }
    HeaderValue::from_str(&value).expect("session cookie should be a valid header value")
}

fn clear_session_cookie(state: &AppState) -> HeaderValue {
    let mut value = String::from("session=; HttpOnly; Path=/; SameSite=Lax; Max-Age=0");
    if state.cookie_secure {
        value.push_str("; Secure");
    }
    HeaderValue::from_str(&value).expect("clear cookie should be a valid header value")
}

async fn create_session(pool: &SqlitePool, user_id: &str) -> anyhow::Result<String> {
    let token = hex_encode(&random_bytes::<32>());
    let token_hash = sha256_hex(token.as_bytes());
    let now = Utc::now();
    let expires_at = now + Duration::days(30);

    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, created_at, expires_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&token_hash)
    .bind(user_id)
    .bind(now.to_rfc3339())
    .bind(expires_at.to_rfc3339())
    .execute(pool)
    .await?;

    Ok(token)
}

/// Lifetime of an ephemeral per-session API token (used by the `board`
/// CLI). Tokens are rotated on every follow-up prompt to the session and
/// revoked as soon as their card reaches Done/Blocked, so 24h is an upper
/// bound rather than the expected lifetime.
const API_TOKEN_TTL_SECS: i64 = 24 * 60 * 60;

/// Upper bound for the optional per-project `pre_worktree_command` hook run
/// before dispatch creates a worktree/session.
const PRE_WORKTREE_COMMAND_TIMEOUT_SECS: u64 = 300;

async fn revoke_api_tokens_for_card(
    pool: &SqlitePool,
    card_id: &str,
) -> Result<(), sqlx::Error> {
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE api_tokens SET revoked_at = ? WHERE card_id = ? AND revoked_at IS NULL",
    )
    .bind(&now)
    .bind(card_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Best-effort revocation used after a card transition has already been
/// committed: a revocation failure must not fail the transition itself.
async fn revoke_api_tokens_for_card_best_effort(pool: &SqlitePool, card_id: &str) {
    if let Err(err) = revoke_api_tokens_for_card(pool, card_id).await {
        tracing::error!("failed to revoke api tokens for card {card_id}: {err}");
    }
}

/// Mint a fresh API token scoped to `project_id` (and bound to the given
/// card/session when known). Any previous active tokens for the same card
/// are revoked first, so a follow-up prompt rotates the token.
async fn mint_api_token(
    pool: &SqlitePool,
    project_id: &str,
    card_id: Option<&str>,
    session_id: Option<&str>,
    agent_slug: Option<&str>,
) -> Result<String, sqlx::Error> {
    if let Some(card_id) = card_id {
        revoke_api_tokens_for_card(pool, card_id).await?;
    }
    let token = hex_encode(&random_bytes::<32>());
    let token_hash = sha256_hex(token.as_bytes());
    let now = Utc::now();
    let expires_at = now + Duration::seconds(API_TOKEN_TTL_SECS);
    sqlx::query(
        "INSERT INTO api_tokens \
         (id, token_hash, project_id, card_id, session_id, agent_slug, created_at, expires_at, revoked_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&token_hash)
    .bind(project_id)
    .bind(card_id)
    .bind(session_id)
    .bind(agent_slug)
    .bind(now.to_rfc3339())
    .bind(expires_at.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(token)
}

async fn bind_api_token_session(
    pool: &SqlitePool,
    token: &str,
    session_id: &str,
) -> Result<(), sqlx::Error> {
    let token_hash = sha256_hex(token.as_bytes());
    sqlx::query("UPDATE api_tokens SET session_id = ? WHERE token_hash = ?")
        .bind(session_id)
        .bind(&token_hash)
        .execute(pool)
        .await?;
    Ok(())
}

/// Normalise a list-kind identifier typed by a human/agent (`Review`,
/// `in-progress`, `In Progress`, `in_progress`) to the stored kind.
fn normalize_list_kind(raw: &str) -> String {
    let trimmed = raw.trim();
    // A UUID (list id) is passed through untouched for id resolution.
    if trimmed.len() == 36
        && trimmed
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return trimmed.to_owned();
    }
    let lowered = trimmed.to_ascii_lowercase().replace('-', "_");
    let joined = lowered.split_whitespace().collect::<Vec<_>>().join("_");
    match joined.as_str() {
        "inprogress" | "in_progress" => "in_progress".to_owned(),
        other => other.to_owned(),
    }
}

/// Prompt section telling a dispatched agent how to use the `board` CLI.
/// The token is embedded in the prompt text (never in the session
/// environment, whose endpoint replaces the whole shell env), so every
/// example prefixes the invocation with BOARD_TOKEN=/BOARD_URL=.
fn board_cli_prefix(state: &AppState, token: &str) -> String {
    format!(
        "BOARD_TOKEN={token} BOARD_URL={}",
        state.board_url.trim_end_matches('/')
    )
}

/// Machine-readable board context as a fenced JSON block. The OpenCode
/// Board plugin prefers this block when recovering credentials from a
/// prompt; the BOARD_TOKEN=/BOARD_URL= prefix remains alongside it for
/// the `board` CLI (and as the plugin's fallback for older sessions).
/// It carries only what the prefix already disclosed (token + URL) plus
/// the card/project ids, and is never logged.
fn board_context_block(url: &str, token: &str, card_id: Option<&str>, project_id: &str) -> String {
    let mut context = serde_json::Map::new();
    context.insert("token".to_owned(), json!(token));
    context.insert("url".to_owned(), json!(url.trim_end_matches('/')));
    if let Some(card_id) = card_id.filter(|id| !id.is_empty()) {
        context.insert("card_id".to_owned(), json!(card_id));
    }
    if !project_id.is_empty() {
        context.insert("project_id".to_owned(), json!(project_id));
    }
    let payload = Value::Object(context).to_string();
    format!("\n\n```board-context\n{payload}\n```\n")
}

fn board_cli_section(state: &AppState, token: &str, card_id: &str, project_id: &str) -> String {
    let prefix = board_cli_prefix(state, token);
    let context_block = board_context_block(
        state.board_url.trim_end_matches('/'),
        token,
        Some(card_id),
        project_id,
    );
    format!(
        "{context_block}\nYou can also manage this board yourself with the `board` CLI \
         (installed at `~/.local/bin/board`). Your shell calls do not share \
         an environment, so prefix every invocation with the token and URL \
         below:\n\n\
         {prefix} board list\n\
         {prefix} board list --list-kind ready\n\
         {prefix} board get {card_id}\n\
         {prefix} board create --title \"Follow-up task\" --list-kind backlog --priority medium --labels cli --description \"...\"\n\
         {prefix} board update {card_id} --priority high\n\
         {prefix} board assign {card_id} <agent-slug>\n\
         {prefix} board comment {card_id} \"Outcome: ...\"\n\
         {prefix} board upload {card_id} screenshot.png\n\
         {prefix} board attachments {card_id}\n\
         {prefix} board download {card_id} <attachment-id> screenshot.png\n\
         {prefix} board move {card_id} review\n\
         {prefix} board wait <other-card-id> --timeout 600\n\n\
         List kinds for move/create/list are: backlog, ready, in_progress, \
         review, done, blocked. Comment your outcome before moving this card \
         to done or blocked, because its token is revoked once it gets there. \
         Attach images to a card with `board upload <card-id> <path>` \
         (PNG/JPEG/GIF/WebP, up to 10 MiB), list them with \
         `board attachments <card-id>`, and save an image a user attached \
         into your worktree with \
         `board download <card-id> <attachment-id> <output-path>`. \
         `board wait` exit codes encode the outcome: 0 = review, 2 = done, \
         3 = blocked, 124 = timeout, 1 = error (including an expired or \
         revoked token).\n"
    )
}

fn user_json(id: &str, email: &str, name: &str, is_admin: bool) -> Value {
    json!({
        "id": id,
        "email": email,
        "name": name,
        "is_admin": is_admin,
    })
}

fn user_json_with_created_at(row: &sqlx::sqlite::SqliteRow) -> Value {
    json!({
        "id": row.get::<String, _>("id"),
        "email": row.get::<String, _>("email"),
        "name": row.get::<String, _>("name"),
        "is_admin": row.get::<i64, _>("is_admin") != 0,
        "created_at": row.get::<String, _>("created_at"),
    })
}

fn normalize_absolute_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| normalize_absolute_path(path))
}

fn is_git_dir(directory: &str) -> bool {
    Path::new(directory).join(".git").exists()
}

/// Per-project ticket start/dispatch behavior. Defaults are deliberately
/// permissive and workflow-agnostic: use OpenCode's default worktree, do
/// not create/checkout a ticket branch, do not add commit instructions to
/// the dispatch prompt, and never auto-finalize or mutate git state.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TicketStartSettings {
    /// `"opencode"` (default: create/use OpenCode worktree) or `"none"`
    /// (run in the project directory without a worktree).
    worktree: String,
    /// `"none"` (default: no branch handling) or `"ticket"` (create/
    /// checkout the configured ticket branch at dispatch and use it in
    /// prompt/auto-finalize behavior).
    branch: String,
    /// Template for the ticket branch name, rendered with `{card_id8}`,
    /// `{card_id}`, `{id8}` / `{id}` placeholders. Only used when
    /// branch handling is enabled (or auto-finalize attaches detached).
    branch_template: String,
    /// `"none"` (default) or `"commit"` (include commit/branch
    /// instructions in the dispatch prompt).
    prompt: String,
    /// `"none"` (default) or `"commit"` (board repairs detached/dirty
    /// worktrees at reconcile by attaching the ticket branch and
    /// committing remaining changes with a card comment).
    auto_finalize: String,
    /// Optional template for the auto-commit message.
    commit_message: Option<String>,
    /// Optional freeform multiline command to run before dispatch/worktree
    /// creation. Unset (`None`) means no commands run; executing it is a
    /// separate concern from storing the setting.
    pre_worktree_command: Option<String>,
    /// Default agent (slug or agent id) assigned to newly created cards
    /// and preferred for unpinned cards at dispatch. The built-in `build`
    /// agent is the default and is always accepted.
    default_agent: String,
}

impl Default for TicketStartSettings {
    fn default() -> Self {
        Self {
            worktree: "opencode".to_owned(),
            branch: "none".to_owned(),
            branch_template: "board/{card_id8}".to_owned(),
            prompt: "none".to_owned(),
            auto_finalize: "none".to_owned(),
            commit_message: None,
            pre_worktree_command: None,
            default_agent: "build".to_owned(),
        }
    }
}

impl TicketStartSettings {
    fn branch_enabled(&self) -> bool {
        self.branch == "ticket"
    }

    fn prompt_commit(&self) -> bool {
        self.prompt == "commit"
    }

    fn auto_finalize_commit(&self) -> bool {
        self.auto_finalize == "commit"
    }

    fn resolve_branch(&self, card_id: &str) -> String {
        let template = self.branch_template.trim();
        let template = if template.is_empty() {
            "board/{card_id8}"
        } else {
            template
        };
        let id8 = card_id8(card_id);
        template
            .replace("{card_id8}", &id8)
            .replace("{id8}", &id8)
            .replace("{card_id}", card_id)
            .replace("{id}", card_id)
    }

    fn resolve_commit_message(&self, card_id: &str) -> String {
        if let Some(template) = self
            .commit_message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let id8 = card_id8(card_id);
            return template
                .replace("{card_id8}", &id8)
                .replace("{id8}", &id8)
                .replace("{card_id}", card_id)
                .replace("{id}", card_id);
        }
        format!(
            "board: auto-commit uncommitted work for ticket {}",
            card_id8(card_id)
        )
    }

    fn to_storage_json(&self) -> Value {
        json!({
            "worktree": self.worktree,
            "branch": self.branch,
            "branch_template": self.branch_template,
            "prompt": self.prompt,
            "auto_finalize": self.auto_finalize,
            "commit_message": self.commit_message,
            "pre_worktree_command": self.pre_worktree_command,
            "default_agent": self.default_agent,
        })
    }

    fn to_api_json(&self) -> Value {
        json!({
            "worktree": self.worktree,
            "worktree_mode": self.worktree,
            "prepare_worktree": self.worktree == "opencode",
            "use_worktree": self.worktree == "opencode",
            "branch": self.branch,
            "branch_mode": self.branch,
            "branch_handling": self.branch,
            "create_branch": self.branch_enabled(),
            "checkout_branch": self.branch_enabled(),
            "branch_template": self.branch_template,
            "branch_name": self.branch_template,
            "prompt": self.prompt,
            "prompt_mode": self.prompt,
            "prompt_instructions": self.prompt,
            "prompt_commit": self.prompt_commit(),
            "commit_instructions": self.prompt_commit(),
            "auto_finalize": self.auto_finalize,
            "auto_finalize_mode": self.auto_finalize,
            "auto_commit": self.auto_finalize_commit(),
            "commit_on_finish": self.auto_finalize_commit(),
            "commit_message": self.commit_message,
            "pre_worktree_command": self.pre_worktree_command,
            "default_agent": self.default_agent,
        })
    }
}

/// Per-project landing configuration. Empty plan fields fall back to the
/// existing file-based discovery (`local .opencode/landing.md` ->
/// `AGENTS.md ## Landing` -> inference -> ask); a configured plan takes
/// precedence over those files. Worktree requirement toggles apply to
/// whichever plan is used (defaults match the existing landing preflight).
#[derive(Clone, Debug, PartialEq, Eq)]
struct LandingSettingsConfig {
    strategy: Option<LandingStrategy>,
    test_commands: Vec<String>,
    conflict_policy: Option<String>,
    require_clean_worktree: bool,
    require_commits_ahead: bool,
    /// Freeform shell run via `sh -c` in the main checkout when a card
    /// is approved and the landing job runs, before landing preflight
    /// (e.g. `git pull --ff-only`). Empty (default) runs nothing. This
    /// is approval prep, not part of the landing plan itself, so it
    /// does not make `is_plan_configured` true.
    pre_landing_command: String,
}

impl Default for LandingSettingsConfig {
    fn default() -> Self {
        Self {
            strategy: None,
            test_commands: Vec::new(),
            conflict_policy: None,
            require_clean_worktree: true,
            require_commits_ahead: true,
            pre_landing_command: String::new(),
        }
    }
}

impl LandingSettingsConfig {
    fn is_plan_configured(&self) -> bool {
        self.strategy.is_some()
            || !self.test_commands.is_empty()
            || self
                .conflict_policy
                .as_deref()
                .is_some_and(|policy| !policy.trim().is_empty())
    }

    fn to_storage_json(&self) -> Value {
        json!({
            "strategy": self.strategy.map(|strategy| strategy.as_str()),
            "test_commands": self.test_commands,
            "conflict_policy": self.conflict_policy,
            "require_clean_worktree": self.require_clean_worktree,
            "require_commits_ahead": self.require_commits_ahead,
            "pre_landing_command": self.pre_landing_command,
        })
    }

    fn to_api_json(&self) -> Value {
        let strategy = self.strategy.map(|strategy| strategy.as_str());
        json!({
            "strategy": strategy,
            "landing_strategy": strategy,
            "test_commands": self.test_commands,
            "test_command": self.test_commands.first(),
            "conflict_policy": self.conflict_policy,
            "require_clean_worktree": self.require_clean_worktree,
            "require_commits_ahead": self.require_commits_ahead,
            "allow_dirty_worktree": !self.require_clean_worktree,
            "allow_no_commits": !self.require_commits_ahead,
            "pre_landing_command": self.pre_landing_command,
            "configured": self.is_plan_configured(),
        })
    }
}

/// Per-project review workflow configuration (`review` section of
/// `projects.settings_json`). The default is the existing human review gate:
/// no AI review runs and humans approve/request changes.
///
/// Modes:
/// - `human`: unchanged human gate (default).
/// - `ai`: an AI reviewer runs when a card reaches Review. `approve` starts
///   the normal serialized landing job immediately when `auto_approve` is
///   true, otherwise stays in Review with the verdict for human approval.
///   `request_changes` can auto-send feedback to the card session (bounded
///   by `max_rounds`) or leave for a human. `needs_human` leaves the card in
///   Review with the verdict visible.
/// - `hybrid`: AI reviews first, but AI approval never auto-starts landing;
///   the card stays in human Review for final approval. Request-changes
///   follows `on_request_changes` within `max_rounds`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ReviewSettings {
    mode: String,
    reviewer_agent: Option<String>,
    reviewer_provider_id: Option<String>,
    reviewer_model: Option<String>,
    reviewer_variant: Option<String>,
    prompt: Option<String>,
    /// `transcript` (default) gives the reviewer title/description, the
    /// card session transcript summary, diff/changed files and test context;
    /// `fresh` runs the reviewer in a fresh session with only the card
    /// title/description and the review prompt.
    context: String,
    /// `auto` (default) auto-sends request-changes feedback to the card
    /// session and returns the card to In Progress (up to `max_rounds`);
    /// `human` leaves request-changes verdicts for a human.
    on_request_changes: String,
    max_rounds: u32,
    auto_approve: bool,
    /// Automatic review trigger. `review` (default) runs when the card
    /// reaches Review.
    trigger: String,
    /// Optional per-project reviewer timeout override (seconds).
    timeout_secs: Option<u64>,
}

impl Default for ReviewSettings {
    fn default() -> Self {
        Self {
            mode: "human".to_owned(),
            reviewer_agent: None,
            reviewer_provider_id: None,
            reviewer_model: None,
            reviewer_variant: None,
            prompt: None,
            context: "transcript".to_owned(),
            on_request_changes: "auto".to_owned(),
            max_rounds: 3,
            auto_approve: true,
            trigger: "review".to_owned(),
            timeout_secs: None,
        }
    }
}

impl ReviewSettings {
    fn is_configured(&self) -> bool {
        *self != ReviewSettings::default()
    }

    fn is_ai_mode(&self) -> bool {
        self.mode == "ai" || self.mode == "hybrid"
    }

    fn is_hybrid(&self) -> bool {
        self.mode == "hybrid"
    }

    fn auto_starts_landing(&self) -> bool {
        self.mode == "ai" && self.auto_approve
    }

    fn to_storage_json(&self) -> Value {
        json!({
            "mode": self.mode,
            "reviewer_agent": self.reviewer_agent,
            "reviewer_provider_id": self.reviewer_provider_id,
            "reviewer_model": self.reviewer_model,
            "reviewer_variant": self.reviewer_variant,
            "prompt": self.prompt,
            "context": self.context,
            "on_request_changes": self.on_request_changes,
            "max_rounds": self.max_rounds,
            "auto_approve": self.auto_approve,
            "trigger": self.trigger,
            "timeout_secs": self.timeout_secs,
        })
    }

    fn to_api_json(&self) -> Value {
        json!({
            "mode": self.mode,
            "review_mode": self.mode,
            "reviewer_agent": self.reviewer_agent,
            "agent": self.reviewer_agent,
            "agent_slug": self.reviewer_agent,
            "reviewer": self.reviewer_agent,
            "reviewer_provider_id": self.reviewer_provider_id,
            "reviewer_model": self.reviewer_model,
            "reviewer_variant": self.reviewer_variant,
            "prompt": self.prompt,
            "review_prompt": self.prompt,
            "prompt_template": self.prompt,
            "context": self.context,
            "review_context": self.context,
            "reviewer_context": self.context,
            "reads_transcript": self.context == "transcript",
            "fresh_session": self.context == "fresh",
            "on_request_changes": self.on_request_changes,
            "auto_send_request_changes": self.on_request_changes == "auto",
            "max_rounds": self.max_rounds,
            "auto_approve": self.auto_approve,
            "trigger": self.trigger,
            "timeout_secs": self.timeout_secs,
            "ai_enabled": self.is_ai_mode(),
            "requires_human_approval": !self.auto_starts_landing(),
            "reviewer_agent_slug": self.reviewer_agent,
            "model": self.reviewer_model,
            "request_changes": self.on_request_changes,
            "human_final_gate": !self.auto_starts_landing(),
            "configured": *self != ReviewSettings::default(),
        })
    }
}

fn review_token(value: &str) -> String {
    value
        .trim()
        .to_ascii_lowercase()
        .replace(['_', ' '], "-")
}

fn parse_review_mode(value: &Value) -> Result<String, String> {
    if value.is_null() {
        return Ok("human".to_owned());
    }
    let Some(text) = value.as_str() else {
        return Err("review mode must be a string".to_owned());
    };
    match review_token(text).as_str() {
        "" | "human" | "manual" | "default" | "off" | "none" | "human-review" => {
            Ok("human".to_owned())
        }
        "ai" | "auto" | "automatic" | "agent" | "ai-review" | "ai-reviewer"
        | "replace-human" | "ai-gate" => Ok("ai".to_owned()),
        "hybrid" | "ai-first" | "ai-human" | "ai-then-human" | "ai-first-then-human"
        | "ai-advisory" | "advisory" | "ai-plus-human" => Ok("hybrid".to_owned()),
        other => Err(format!(
            "unknown review mode `{other}` (allowed: human, ai, hybrid)"
        )),
    }
}

fn parse_review_context(value: &Value, field: &str) -> Result<String, String> {
    if value.is_null() {
        return Ok("transcript".to_owned());
    }
    if let Some(flag) = setting_bool(value) {
        let fresh_key = matches!(
            review_token(field).as_str(),
            "fresh-session"
                | "use-fresh-session"
                | "reviewer-fresh-session"
                | "fresh"
        );
        let reads_transcript = if fresh_key { !flag } else { flag };
        return Ok(if reads_transcript {
            "transcript".to_owned()
        } else {
            "fresh".to_owned()
        });
    }
    let Some(text) = value.as_str() else {
        return Err("review context must be a string or boolean".to_owned());
    };
    match review_token(text).as_str() {
        "" | "transcript" | "full" | "read" | "card" | "session" | "transcript-diff"
        | "transcript-and-diff" | "diff" | "all" | "context" => Ok("transcript".to_owned()),
        "fresh" | "none" | "minimal" | "prompt-only" | "no-context" | "title"
        | "title-only" => Ok("fresh".to_owned()),
        other => Err(format!(
            "unknown review context `{other}` (allowed: transcript, fresh)"
        )),
    }
}

fn parse_on_request_changes(value: &Value) -> Result<String, String> {
    if value.is_null() {
        return Ok("auto".to_owned());
    }
    if let Some(flag) = setting_bool(value) {
        return Ok(if flag { "auto" } else { "human" }.to_owned());
    }
    let Some(text) = value.as_str() else {
        return Err("on_request_changes must be a string or boolean".to_owned());
    };
    match review_token(text).as_str() {
        "" | "auto" | "agent" | "send" | "auto-send" | "send-to-agent" | "return"
        | "return-to-agent" | "in-progress" | "loop" | "automatic" => Ok("auto".to_owned()),
        "human" | "manual" | "leave" | "leave-for-human" | "none" | "off" | "disabled" => {
            Ok("human".to_owned())
        }
        other => Err(format!(
            "unknown on_request_changes setting `{other}` (allowed: auto, human)"
        )),
    }
}

fn parse_max_rounds(value: &Value) -> Result<u32, String> {
    if value.is_null() {
        return Ok(ReviewSettings::default().max_rounds);
    }
    let raw = match value {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().filter(|n| *n >= 0).map(|n| n as u64)),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    };
    let Some(rounds) = raw else {
        return Err("max_rounds must be a non-negative integer".to_owned());
    };
    if rounds > 100 {
        return Err("max_rounds must be at most 100".to_owned());
    }
    Ok(rounds as u32)
}

fn parse_review_trigger(value: &Value) -> Result<String, String> {
    if value.is_null() {
        return Ok("review".to_owned());
    }
    let Some(text) = value.as_str() else {
        return Err("review trigger must be a string".to_owned());
    };
    match review_token(text).as_str() {
        "" | "review" | "on-review" | "on-review-entry" | "review-entry" | "when-review"
        | "auto" | "automatic" => Ok("review".to_owned()),
        other => Err(format!(
            "unknown review trigger `{other}` (allowed: review)"
        )),
    }
}

fn review_optional_string(value: &Value, field: &str) -> Result<Option<String>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(text) = value.as_str() else {
        return Err(format!("{field} must be a string or null"));
    };
    let trimmed = text.trim();
    Ok(if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    })
}

fn normalize_review_settings(
    base: &ReviewSettings,
    value: &Value,
) -> Result<ReviewSettings, String> {
    let Some(obj) = value.as_object() else {
        return Err("review settings must be a JSON object".to_owned());
    };
    let mut next = base.clone();
    let get = |keys: &[&'static str]| -> Option<(&'static str, &Value)> {
        keys.iter()
            .find_map(|key| obj.get(*key).map(|value| (*key, value)))
    };

    if let Some((_, raw)) = get(&["mode", "review_mode", "reviewMode", "type"]) {
        next.mode = parse_review_mode(raw)?;
    }
    if let Some((_, raw)) = get(&[
        "reviewer_agent",
        "reviewer_agent_slug",
        "reviewerAgent",
        "review_agent",
        "agent_slug",
        "agent",
        "reviewer",
    ]) {
        next.reviewer_agent = review_optional_string(raw, "reviewer_agent")?;
    }
    let context_field = get(&[
        "context",
        "review_context",
        "reviewContext",
        "reviewer_context",
        "reviewerContext",
        "transcript",
        "reads_transcript",
        "read_transcript",
        "use_transcript",
        "include_transcript",
        "fresh_session",
        "use_fresh_session",
        "reviewer_fresh_session",
    ]);
    if let Some((field, raw)) = context_field {
        next.context = parse_review_context(raw, field)?;
    }
    if let Some((_, raw)) = get(&[
        "prompt",
        "review_prompt",
        "reviewPrompt",
        "review_prompt_template",
        "reviewPromptTemplate",
        "prompt_template",
        "promptTemplate",
        "template",
        "instructions",
        "review_instructions",
    ]) {
        next.prompt = review_optional_string(raw, "prompt")?;
    }
    if let Some((_, raw)) = get(&[
        "on_request_changes",
        "onRequestChanges",
        "request_changes",
        "on_changes",
        "feedback_mode",
    ]) {
        next.on_request_changes = parse_on_request_changes(raw)?;
    }
    if let Some((_, raw)) = get(&[
        "max_rounds",
        "maxRounds",
        "max_review_rounds",
        "maxReviewRounds",
        "rounds",
    ]) {
        next.max_rounds = parse_max_rounds(raw)?;
    }
    if let Some((_, raw)) = get(&["auto_approve", "autoApprove", "auto_land", "land_on_approve"]) {
        next.auto_approve = if raw.is_null() {
            ReviewSettings::default().auto_approve
        } else {
            setting_bool(raw).ok_or_else(|| "auto_approve must be a boolean".to_owned())?
        };
    }
    if let Some((_, raw)) = get(&["trigger", "review_trigger", "when"]) {
        next.trigger = parse_review_trigger(raw)?;
    }
    if let Some((_, raw)) = get(&["timeout_secs", "timeout", "review_timeout_secs"]) {
        if raw.is_null() {
            next.timeout_secs = None;
        } else {
            let Some(secs) = raw
                .as_u64()
                .or_else(|| raw.as_str().and_then(|text| text.trim().parse::<u64>().ok()))
            else {
                return Err("review timeout_secs must be a non-negative integer".to_owned());
            };
            next.timeout_secs = Some(secs.max(1));
        }
    }

    let provider_present = [
        "reviewer_provider_id",
        "reviewerProviderId",
        "review_provider_id",
        "provider_id",
        "providerId",
    ]
    .iter()
    .any(|key| obj.contains_key(*key));
    let model_present = [
        "reviewer_model",
        "reviewerModel",
        "review_model",
        "model",
        "model_id",
        "modelId",
    ]
    .iter()
    .any(|key| obj.contains_key(*key));
    let variant_present = [
        "reviewer_variant",
        "reviewerVariant",
        "review_variant",
        "variant",
    ]
    .iter()
    .any(|key| obj.contains_key(*key));
    let mut provider_cleared = false;
    let mut model_cleared = false;
    if provider_present {
        if let Some((_, raw)) = get(&[
            "reviewer_provider_id",
            "reviewerProviderId",
            "review_provider_id",
            "provider_id",
            "providerId",
        ]) {
            next.reviewer_provider_id = review_optional_string(raw, "reviewer_provider_id")?;
            provider_cleared = next.reviewer_provider_id.is_none();
        }
    }
    if model_present {
        if let Some((_, raw)) = get(&[
            "reviewer_model",
            "reviewerModel",
            "review_model",
            "model",
            "model_id",
            "modelId",
        ]) {
            next.reviewer_model = review_optional_string(raw, "reviewer_model")?;
            model_cleared = next.reviewer_model.is_none();
        }
    }
    if variant_present {
        if let Some((_, raw)) = get(&[
            "reviewer_variant",
            "reviewerVariant",
            "review_variant",
            "variant",
        ]) {
            next.reviewer_variant = review_optional_string(raw, "reviewer_variant")?;
        }
    }
    // Accept a combined `provider/model#variant` string in reviewer_model
    // when a provider field is also present; otherwise keep the raw value
    // (some callers store a combined model label).
    if let Some(model) = next.reviewer_model.clone() {
        if model.contains('/') && next.reviewer_provider_id.is_some() {
            let (base, variant) = match model.split_once('#') {
                Some((base, variant)) => (base, Some(variant.trim().to_owned())),
                None => (model.as_str(), None),
            };
            if let Some((provider, model_id)) = base.split_once('/') {
                let provider = provider.trim();
                let model_id = model_id.trim();
                if !provider.is_empty() && !model_id.is_empty() {
                    next.reviewer_provider_id = Some(provider.to_owned());
                    next.reviewer_model = Some(model_id.to_owned());
                    if !variant_present {
                        next.reviewer_variant =
                            variant.filter(|text| !text.is_empty());
                    }
                }
            }
        }
    }
    let _ = (provider_cleared, model_cleared);
    Ok(next)
}

/// Per-project configuration persisted in `projects.settings_json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProjectSettings {
    ticket_start: TicketStartSettings,
    landing: LandingSettingsConfig,
    review: ReviewSettings,
    /// Landing setup acknowledgement (and, for older projects, the shared
    /// "use defaults" acknowledgement from the first-approval prompt).
    acknowledged: bool,
    /// First-run workflow setup prompt state: the project has surfaced
    /// the first-Ready workflow prompt once, and/or the user explicitly
    /// acknowledged using defaults for the combined start+landing setup.
    workflow_prompted: bool,
    workflow_acknowledged: bool,
    /// First-review review-policy acknowledgement: the project has either
    /// explicitly chosen the human-review default or configured AI/hybrid
    /// review, so the one-time first-review prompt must never reappear.
    review_prompted: bool,
    review_acknowledged: bool,
}

impl ProjectSettings {
    fn to_storage_json(&self) -> Value {
        json!({
            "ticket_start": self.ticket_start.to_storage_json(),
            "landing": self.landing.to_storage_json(),
            "review": self.review.to_storage_json(),
            "acknowledged": self.acknowledged,
            "workflow_prompted": self.workflow_prompted,
            "workflow_acknowledged": self.workflow_acknowledged,
            "review_prompted": self.review_prompted,
            "review_acknowledged": self.review_acknowledged,
        })
    }

    fn to_storage_string(&self) -> String {
        serde_json::to_string(&self.to_storage_json()).unwrap_or_else(|_| "{}".to_owned())
    }

    fn to_api_json(&self) -> Value {
        let ticket_start = self.ticket_start.to_api_json();
        let landing = self.landing.to_api_json();
        let review = self.review.to_api_json();
        json!({
            "ticket_start": ticket_start,
            "landing": landing,
            "review": review,
            "settings": {
                "ticket_start": ticket_start,
                "landing": landing,
                "review": review,
            },
        })
    }
}

fn project_settings_from_stored(raw: &str) -> ProjectSettings {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return ProjectSettings::default();
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return ProjectSettings::default();
    };
    apply_project_settings_patch(&ProjectSettings::default(), &value)
        .unwrap_or_default()
}

fn project_settings_from_row(row: &sqlx::sqlite::SqliteRow) -> ProjectSettings {
    let raw: String = row
        .try_get::<Option<String>, _>("settings_json")
        .ok()
        .flatten()
        .unwrap_or_default();
    project_settings_from_stored(&raw)
}

fn setting_token(value: &str) -> String {
    value.trim().to_ascii_lowercase().replace('_', "-")
}

fn setting_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|n| n != 0),
        Value::String(text) => match setting_token(text).as_str() {
            "true" | "yes" | "on" | "1" | "enabled" | "enable" => Some(true),
            "false" | "no" | "off" | "0" | "disabled" | "disable" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_worktree_setting(value: &Value) -> Result<String, String> {
    if value.is_null() {
        return Ok("opencode".to_owned());
    }
    if let Some(flag) = setting_bool(value) {
        return Ok(if flag { "opencode" } else { "none" }.to_owned());
    }
    let Some(text) = value.as_str() else {
        return Err("worktree must be a string or boolean".to_owned());
    };
    match setting_token(text).as_str() {
        "" | "opencode" | "default" | "worktree" | "git-worktree" | "create" | "enabled"
        | "enable" | "on" => Ok("opencode".to_owned()),
        "none" | "off" | "disabled" | "disable" | "in-place" | "project" | "directory" => {
            Ok("none".to_owned())
        }
        other => Err(format!(
            "unknown worktree setting `{other}` (allowed: opencode, none)"
        )),
    }
}

fn parse_branch_setting(value: &Value) -> Result<String, String> {
    if value.is_null() {
        return Ok("none".to_owned());
    }
    if let Some(flag) = setting_bool(value) {
        return Ok(if flag { "ticket" } else { "none" }.to_owned());
    }
    let Some(text) = value.as_str() else {
        return Err("branch must be a string or boolean".to_owned());
    };
    match setting_token(text).as_str() {
        "" | "none" | "off" | "disabled" | "disable" | "in-place" | "leave" => {
            Ok("none".to_owned())
        }
        "ticket" | "ticket-branch" | "branch" | "create" | "checkout" | "auto" | "required"
        | "board" | "enabled" | "on" => Ok("ticket".to_owned()),
        other => Err(format!(
            "unknown branch setting `{other}` (allowed: none, ticket)"
        )),
    }
}

fn parse_commit_toggle(value: &Value, field: &str) -> Result<String, String> {
    if value.is_null() {
        return Ok("none".to_owned());
    }
    if let Some(flag) = setting_bool(value) {
        return Ok(if flag { "commit" } else { "none" }.to_owned());
    }
    let Some(text) = value.as_str() else {
        return Err(format!("{field} must be a string or boolean"));
    };
    match setting_token(text).as_str() {
        "" | "none" | "off" | "disabled" | "disable" | "optional" | "never" => {
            Ok("none".to_owned())
        }
        "commit" | "auto" | "auto-commit" | "auto-finalize" | "finalize" | "required"
        | "enabled" | "on" | "commit-and-clean" => {
            Ok("commit".to_owned())
        }
        other => Err(format!(
            "unknown {field} setting `{other}` (allowed: none, commit)"
        )),
    }
}

/// Normalize a default-agent value: unset/empty and the built-in `build`
/// agent (case-insensitive) all resolve to `build`; any other slug or id is
/// kept trimmed as given.
fn normalize_default_agent(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("build") {
        "build"
    } else {
        trimmed
    }
}

fn parse_default_agent_setting(value: &Value) -> Result<String, String> {
    if value.is_null() {
        return Ok("build".to_owned());
    }
    let Some(text) = value.as_str() else {
        return Err("default_agent must be a string or null".to_owned());
    };
    Ok(normalize_default_agent(text).to_owned())
}

fn normalize_ticket_start_settings(
    base: &TicketStartSettings,
    value: &Value,
) -> Result<TicketStartSettings, String> {
    let Some(obj) = value.as_object() else {
        return Err("ticket_start settings must be a JSON object".to_owned());
    };
    let mut next = base.clone();
    let get = |keys: &[&str]| -> Option<&Value> {
        keys.iter().find_map(|key| obj.get(*key))
    };

    if let Some(raw) = get(&[
        "worktree",
        "worktree_mode",
        "worktree_prepare",
        "worktree_preparation",
        "prepare_worktree",
        "use_worktree",
        "worktree_enabled",
    ]) {
        next.worktree = parse_worktree_setting(raw)?;
    }
    if let Some(raw) = get(&[
        "branch",
        "branch_mode",
        "branch_handling",
        "branch_strategy",
        "create_branch",
        "checkout_branch",
        "ticket_branch_enabled",
    ]) {
        let branch_template_present = get(&[
            "branch_template",
            "branch_name",
            "branch_pattern",
            "ticket_branch_template",
            "ticket_branch_name",
            "branch_format",
        ])
        .is_some();
        let raw_template = raw.as_str().map(str::trim).filter(|text| {
            let token = setting_token(text);
            !token.is_empty()
                && !matches!(
                    token.as_str(),
                    "none"
                        | "off"
                        | "disabled"
                        | "disable"
                        | "in-place"
                        | "leave"
                        | "ticket"
                        | "ticket-branch"
                        | "branch"
                        | "create"
                        | "checkout"
                        | "auto"
                        | "required"
                        | "board"
                        | "enabled"
                        | "on"
                        | "true"
                        | "yes"
                        | "false"
                        | "no"
                )
                && (token.contains('{') || token.contains('/'))
        });
        if let Some(template) = raw_template {
            next.branch = "ticket".to_owned();
            if !branch_template_present {
                next.branch_template = template.to_owned();
            }
        } else {
            next.branch = parse_branch_setting(raw)?;
        }
    }
    if let Some(raw) = get(&[
        "branch_template",
        "branch_name",
        "branch_pattern",
        "ticket_branch_template",
        "ticket_branch_name",
        "branch_format",
    ]) {
        if raw.is_null() {
            next.branch_template = TicketStartSettings::default().branch_template;
        } else if let Some(text) = raw.as_str() {
            let trimmed = text.trim();
            next.branch_template = if trimmed.is_empty() {
                TicketStartSettings::default().branch_template
            } else {
                trimmed.to_owned()
            };
        } else {
            return Err("branch_template must be a string".to_owned());
        }
    }
    if let Some(raw) = get(&[
        "prompt",
        "prompt_mode",
        "prompt_instructions",
        "instructions",
        "commit_instructions",
        "prompt_commit",
        "commit_prompt",
        "require_commit",
        "tell_agent_to_commit",
        "commit_instruction",
    ]) {
        next.prompt = parse_commit_toggle(raw, "prompt")?;
    }
    if let Some(raw) = get(&[
        "auto_finalize",
        "auto_finalize_mode",
        "auto_commit",
        "commit_on_finish",
        "auto_commit_on_finish",
        "auto_finalize_worktree",
        "finalize",
    ]) {
        next.auto_finalize = parse_commit_toggle(raw, "auto_finalize")?;
    }
    if let Some(raw) = get(&[
        "commit_message",
        "auto_commit_message",
        "finalize_commit_message",
        "commit_message_template",
    ]) {
        if raw.is_null() {
            next.commit_message = None;
        } else if let Some(text) = raw.as_str() {
            let trimmed = text.trim();
            next.commit_message = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
        } else {
            return Err("commit_message must be a string".to_owned());
        }
    }
    if let Some(raw) = get(&[
        "pre_worktree_command",
        "pre_worktree_commands",
        "pre_dispatch_command",
        "before_worktree_command",
    ]) {
        if raw.is_null() {
            next.pre_worktree_command = None;
        } else if let Some(text) = raw.as_str() {
            let trimmed = text.trim();
            next.pre_worktree_command = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
        } else {
            return Err("pre_worktree_command must be a string or null".to_owned());
        }
    }
    if let Some(raw) = get(&[
        "default_agent",
        "default-agent",
        "defaultAgent",
        "default_agent_slug",
        "default-agent-slug",
        "defaultAgentSlug",
        "default_agent_id",
        "default-agent-id",
        "defaultAgentId",
        "agent",
        "agent_slug",
    ]) {
        next.default_agent = parse_default_agent_setting(raw)?;
    }
    Ok(next)
}

fn parse_strategy_setting(value: &Value) -> Result<Option<LandingStrategy>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(text) = value.as_str() else {
        return Err("landing strategy must be a string or null".to_owned());
    };
    let norm = text
        .trim()
        .trim_matches('`')
        .trim()
        .trim_end_matches(['.', ','])
        .trim()
        .to_ascii_lowercase()
        .replace(['_', ' '], "-");
    if norm.is_empty() || norm == "auto" || norm == "discover" || norm == "none" {
        return Ok(None);
    }
    landing_strategy_from_name(&norm)
        .map(Some)
        .ok_or_else(|| {
            format!(
                "unknown landing strategy `{norm}` (allowed: merge, squash, rebase-ff, mark-done-only)"
            )
        })
}

fn parse_test_commands_setting(value: &Value) -> Result<Vec<String>, String> {
    let mut commands: Vec<String> = Vec::new();
    let mut push = |raw: &str| {
        let command = strip_wrapping_backticks(raw);
        if !command.is_empty() && !commands.contains(&command) {
            commands.push(command);
        }
    };
    match value {
        Value::Null => {}
        Value::String(text) => push(text),
        Value::Array(items) => {
            for item in items {
                let Some(command) = item.as_str() else {
                    return Err("test_commands entries must be strings".to_owned());
                };
                push(command);
            }
        }
        _ => return Err("test_commands must be a string or array of strings".to_owned()),
    }
    Ok(commands)
}

/// Maximum accepted length for the freeform pre-landing command.
const PRE_LANDING_COMMAND_MAX_CHARS: usize = 100_000;

fn parse_pre_landing_command_setting(value: &Value) -> Result<String, String> {
    let text = match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            let mut parts: Vec<String> = Vec::new();
            for item in items {
                let Some(part) = item.as_str() else {
                    return Err("pre_landing_command entries must be strings".to_owned());
                };
                if !part.trim().is_empty() {
                    parts.push(part.trim().to_owned());
                }
            }
            parts.join("\n")
        }
        _ => {
            return Err(
                "pre_landing_command must be a string or null".to_owned(),
            )
        }
    };
    let trimmed = text.trim().to_owned();
    if trimmed.chars().count() > PRE_LANDING_COMMAND_MAX_CHARS {
        return Err(format!(
            "pre_landing_command must be at most {PRE_LANDING_COMMAND_MAX_CHARS} characters"
        ));
    }
    Ok(trimmed)
}

fn normalize_landing_settings(
    base: &LandingSettingsConfig,
    value: &Value,
) -> Result<LandingSettingsConfig, String> {
    let Some(obj) = value.as_object() else {
        return Err("landing settings must be a JSON object".to_owned());
    };
    let mut next = base.clone();
    let get = |keys: &[&str]| -> Option<&Value> {
        keys.iter().find_map(|key| obj.get(*key))
    };

    if let Some(raw) = get(&["strategy", "landing_strategy", "mode"]) {
        next.strategy = parse_strategy_setting(raw)?;
    }
    if let Some(raw) = get(&[
        "test_commands",
        "test-commands",
        "tests",
        "test_command",
        "test-command",
        "test",
    ]) {
        next.test_commands = parse_test_commands_setting(raw)?;
    }
    if let Some(raw) = get(&["conflict_policy", "conflict-policy", "conflicts"]) {
        if raw.is_null() {
            next.conflict_policy = None;
        } else if let Some(text) = raw.as_str() {
            let trimmed = text.trim();
            next.conflict_policy = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
        } else {
            return Err("conflict_policy must be a string or null".to_owned());
        }
    }
    if let Some(raw) = get(&[
        "require_clean_worktree",
        "require-clean-worktree",
        "clean_worktree",
        "require_clean",
        "worktree_clean",
    ]) {
        if raw.is_null() {
            next.require_clean_worktree = true;
        } else {
            let flag = setting_bool(raw)
                .ok_or_else(|| "require_clean_worktree must be a boolean".to_owned())?;
            next.require_clean_worktree = flag;
        }
    }
    if let Some(raw) = get(&["allow_dirty_worktree", "allow_dirty", "allow_uncommitted"]) {
        if raw.is_null() {
            next.require_clean_worktree = true;
        } else {
            let flag = setting_bool(raw)
                .ok_or_else(|| "allow_dirty_worktree must be a boolean".to_owned())?;
            next.require_clean_worktree = !flag;
        }
    }
    if let Some(raw) = get(&[
        "require_commits_ahead",
        "require-commits-ahead",
        "require_commit_ahead",
        "require_commits",
        "commits_ahead",
    ]) {
        if raw.is_null() {
            next.require_commits_ahead = true;
        } else {
            let flag = setting_bool(raw)
                .ok_or_else(|| "require_commits_ahead must be a boolean".to_owned())?;
            next.require_commits_ahead = flag;
        }
    }
    if let Some(raw) = get(&["allow_no_commits", "allow_empty_branch", "allow_zero_commits"]) {
        if raw.is_null() {
            next.require_commits_ahead = true;
        } else {
            let flag = setting_bool(raw)
                .ok_or_else(|| "allow_no_commits must be a boolean".to_owned())?;
            next.require_commits_ahead = !flag;
        }
    }
    if let Some(raw) = get(&[
        "pre_landing_command",
        "pre-landing-command",
        "pre_landing_commands",
        "pre-landing-commands",
        "before_landing_command",
    ]) {
        next.pre_landing_command = parse_pre_landing_command_setting(raw)?;
    }
    Ok(next)
}

fn first_present_setting<'a>(
    obj: &'a serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<&'a Value> {
    keys.iter().find_map(|key| obj.get(*key))
}

const TICKET_START_SECTION_KEYS: [&str; 6] = [
    "ticket_start",
    "ticketStart",
    "start",
    "start_of_work",
    "ticket_start_settings",
    "dispatch",
];
const LANDING_SECTION_KEYS: [&str; 6] = [
    "landing",
    "landing_settings",
    "landingSettings",
    "landing_config",
    "landingConfig",
    "completion",
];
const REVIEW_SECTION_KEYS: [&str; 8] = [
    "review",
    "review_settings",
    "reviewSettings",
    "review_config",
    "reviewConfig",
    "reviewer",
    "review_workflow",
    "reviewWorkflow",
];
const REVIEW_INLINE_FIELD_KEYS: [&str; 42] = [
    "review_mode",
    "reviewer_agent",
    "reviewerAgent",
    "review_agent",
    "reviewer_provider_id",
    "reviewerProviderId",
    "review_provider_id",
    "reviewer_model",
    "reviewerModel",
    "review_model",
    "reviewer_variant",
    "reviewerVariant",
    "review_variant",
    "review_prompt",
    "reviewPrompt",
    "review_prompt_template",
    "reviewPromptTemplate",
    "review_context",
    "reviewContext",
    "reviewer_context",
    "reviewerContext",
    "reads_transcript",
    "read_transcript",
    "use_transcript",
    "include_transcript",
    "fresh_session",
    "use_fresh_session",
    "reviewer_fresh_session",
    "on_request_changes",
    "onRequestChanges",
    "max_rounds",
    "maxRounds",
    "auto_approve",
    "autoApprove",
    "auto_land",
    "review_trigger",
    "review_instructions",
    "review_workflow",
    "reviewer",
    "reviewer_agent_slug",
    "request_changes",
    "human_final_gate",
];
const REVIEW_FIELD_KEYS: &[&str] = &[
    "review_mode",
    "reviewer_agent",
    "reviewerAgent",
    "review_agent",
    "reviewer_agent_slug",
    "reviewer_provider_id",
    "reviewerProviderId",
    "review_provider_id",
    "reviewer_model",
    "reviewerModel",
    "review_model",
    "reviewer_variant",
    "reviewerVariant",
    "review_variant",
    "review_prompt",
    "reviewPrompt",
    "review_prompt_template",
    "reviewPromptTemplate",
    "review_context",
    "reviewContext",
    "reviewer_context",
    "reviewerContext",
    "reads_transcript",
    "read_transcript",
    "use_transcript",
    "include_transcript",
    "fresh_session",
    "use_fresh_session",
    "reviewer_fresh_session",
    "on_request_changes",
    "onRequestChanges",
    "request_changes",
    "max_rounds",
    "maxRounds",
    "auto_approve",
    "autoApprove",
    "auto_land",
    "review_trigger",
    "review_instructions",
    "review_workflow",
    "reviewer",
    "human_final_gate",
];
const TICKET_START_FIELD_KEYS: [&str; 44] = [
    "worktree",
    "worktree_mode",
    "worktree_prepare",
    "worktree_preparation",
    "prepare_worktree",
    "use_worktree",
    "worktree_enabled",
    "branch",
    "branch_mode",
    "branch_handling",
    "branch_strategy",
    "create_branch",
    "checkout_branch",
    "ticket_branch_enabled",
    "branch_template",
    "branch_name",
    "branch_pattern",
    "ticket_branch_template",
    "ticket_branch_name",
    "branch_format",
    "prompt",
    "prompt_mode",
    "prompt_instructions",
    "instructions",
    "commit_instructions",
    "prompt_commit",
    "commit_prompt",
    "require_commit",
    "tell_agent_to_commit",
    "pre_worktree_command",
    "pre_worktree_commands",
    "pre_dispatch_command",
    "before_worktree_command",
    "default_agent",
    "default-agent",
    "defaultAgent",
    "default_agent_slug",
    "default-agent-slug",
    "defaultAgentSlug",
    "default_agent_id",
    "default-agent-id",
    "defaultAgentId",
    "agent",
    "agent_slug",
];
const LANDING_FIELD_KEYS: [&str; 25] = [
    "strategy",
    "landing_strategy",
    "mode",
    "test_commands",
    "test-commands",
    "tests",
    "test_command",
    "test-command",
    "test",
    "conflict_policy",
    "conflict-policy",
    "conflicts",
    "require_clean_worktree",
    "require-clean-worktree",
    "clean_worktree",
    "require_clean",
    "worktree_clean",
    "require_commits_ahead",
    "require-commits-ahead",
    "require_commit_ahead",
    "pre_landing_command",
    "pre-landing-command",
    "pre_landing_commands",
    "pre-landing-commands",
    "before_landing_command",
];

fn apply_project_settings_patch(
    existing: &ProjectSettings,
    payload: &Value,
) -> Result<ProjectSettings, String> {
    let Some(obj) = payload.as_object() else {
        return Err("settings payload must be a JSON object".to_owned());
    };
    let mut next = existing.clone();
    if obj
        .get("reset")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        next = ProjectSettings::default();
    }
    if let Some(items) = obj.get("reset").and_then(Value::as_array) {
        for item in items.iter().filter_map(Value::as_str) {
            match setting_token(item).as_str() {
                "ticket-start" | "start" | "ticket" | "dispatch" => {
                    next.ticket_start = TicketStartSettings::default();
                }
                "landing" | "landing-settings" | "landing-config" => {
                    next.landing = LandingSettingsConfig::default();
                }
                "review" | "review-settings" | "review-config" | "reviewer"
                | "review-workflow" => {
                    next.review = ReviewSettings::default();
                }
                "all" => next = ProjectSettings::default(),
                _ => {}
            }
        }
    }
    if let Some(reset_obj) = obj.get("reset").and_then(Value::as_object) {
        for (key, raw) in reset_obj {
            if !setting_bool(raw).unwrap_or(false) {
                continue;
            }
            match setting_token(key).as_str() {
                "ticket-start" | "start" | "ticket" | "dispatch" => {
                    next.ticket_start = TicketStartSettings::default();
                }
                "landing" | "landing-settings" | "landing-config" => {
                    next.landing = LandingSettingsConfig::default();
                }
                "review" | "review-settings" | "review-config" | "reviewer"
                | "review-workflow" => {
                    next.review = ReviewSettings::default();
                }
                "all" => next = ProjectSettings::default(),
                _ => {}
            }
        }
    }
    if let Some(inner) = obj.get("settings").filter(|value| value.is_object()) {
        next = apply_project_settings_patch(&next, inner)?;
    }

    if let Some(raw) = first_present_setting(obj, &TICKET_START_SECTION_KEYS) {
        if raw.is_null() {
            next.ticket_start = TicketStartSettings::default();
        } else {
            next.ticket_start = normalize_ticket_start_settings(&next.ticket_start, raw)?;
        }
    } else {
        let inline: serde_json::Map<String, Value> = obj
            .iter()
            .filter(|(key, _)| {
                TICKET_START_FIELD_KEYS.contains(&key.as_str())
                    || matches!(
                        key.as_str(),
                        "auto_finalize"
                            | "auto_finalize_mode"
                            | "auto_commit"
                            | "commit_on_finish"
                            | "auto_commit_on_finish"
                            | "auto_finalize_worktree"
                            | "finalize"
                            | "commit_message"
                            | "auto_commit_message"
                            | "finalize_commit_message"
                            | "commit_message_template"
                            | "commit_instruction"
                    )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !inline.is_empty() {
            next.ticket_start = normalize_ticket_start_settings(
                &next.ticket_start,
                &Value::Object(inline),
            )?;
        }
    }

    if let Some(raw) = obj.get("acknowledged") {
        let flag = if raw.is_null() {
            true
        } else {
            setting_bool(raw).ok_or_else(|| "acknowledged must be a boolean".to_owned())?
        };
        next.acknowledged = flag;
        next.workflow_acknowledged = flag;
    }
    if let Some(raw) = obj.get("workflow_acknowledged") {
        next.workflow_acknowledged = if raw.is_null() {
            true
        } else {
            setting_bool(raw)
                .ok_or_else(|| "workflow_acknowledged must be a boolean".to_owned())?
        };
    }
    if let Some(raw) = obj.get("workflow_prompted") {
        next.workflow_prompted = if raw.is_null() {
            true
        } else {
            setting_bool(raw)
                .ok_or_else(|| "workflow_prompted must be a boolean".to_owned())?
        };
    }
    if obj
        .get("use_defaults")
        .and_then(setting_bool)
        .unwrap_or(false)
    {
        next.acknowledged = true;
        next.workflow_acknowledged = true;
        next.workflow_prompted = true;
        // "Use defaults" in the combined workflow setup also records the
        // human-review default as acknowledged.
        next.review_acknowledged = true;
        next.review_prompted = true;
    }
    if let Some(raw) = obj.get("review_acknowledged") {
        next.review_acknowledged = if raw.is_null() {
            true
        } else {
            setting_bool(raw)
                .ok_or_else(|| "review_acknowledged must be a boolean".to_owned())?
        };
    }
    if let Some(raw) = obj.get("review_prompted") {
        next.review_prompted = if raw.is_null() {
            true
        } else {
            setting_bool(raw).ok_or_else(|| "review_prompted must be a boolean".to_owned())?
        };
    }

    // Note: merely parsing a review section (including re-loading the
    // stored section) does NOT acknowledge the first-review prompt; the
    // settings endpoints set `review_acknowledged` when a user explicitly
    // saves a review policy (see `payload_mentions_review_settings`).
    if let Some(raw) = first_present_setting(obj, &REVIEW_SECTION_KEYS) {
        if raw.is_null() {
            next.review = ReviewSettings::default();
        } else {
            next.review = normalize_review_settings(&next.review, raw)?;
        }
    } else {
        let inline: serde_json::Map<String, Value> = obj
            .iter()
            .filter(|(key, _)| REVIEW_FIELD_KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !inline.is_empty() {
            next.review =
                normalize_review_settings(&next.review, &Value::Object(inline))?;
        }
    }

    if let Some(raw) = first_present_setting(obj, &LANDING_SECTION_KEYS) {
        if raw.is_null() {
            next.landing = LandingSettingsConfig::default();
        } else {
            next.landing = normalize_landing_settings(&next.landing, raw)?;
        }
    } else {
        let inline: serde_json::Map<String, Value> = obj
            .iter()
            .filter(|(key, _)| {
                LANDING_FIELD_KEYS.contains(&key.as_str())
                    || matches!(
                        key.as_str(),
                        "allow_dirty_worktree"
                            | "allow_dirty"
                            | "allow_uncommitted"
                            | "require_commits"
                            | "commits_ahead"
                            | "allow_no_commits"
                            | "allow_empty_branch"
                            | "allow_zero_commits"
                    )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !inline.is_empty() {
            next.landing =
                normalize_landing_settings(&next.landing, &Value::Object(inline))?;
        }
    }

    if let Some(raw) = first_present_setting(obj, &REVIEW_SECTION_KEYS) {
        if raw.is_null() {
            next.review = ReviewSettings::default();
        } else {
            next.review = normalize_review_settings(&next.review, raw)?;
        }
    } else {
        let inline: serde_json::Map<String, Value> = obj
            .iter()
            .filter(|(key, _)| {
                REVIEW_INLINE_FIELD_KEYS.contains(&key.as_str())
                    || matches!(
                        key.as_str(),
                        "review_mode"
                            | "prompt"
                            | "prompt_template"
                            | "context"
                            | "trigger"
                            | "instructions"
                    )
            })
            .filter(|(key, _)| {
                // `prompt`/`instructions` also belong to ticket_start when
                // present alongside start fields; only treat them as review
                // inline when no ticket_start section was supplied and a
                // review-specific key is present. Handled below.
                REVIEW_INLINE_FIELD_KEYS.contains(&key.as_str())
                    || matches!(
                        key.as_str(),
                        "review_mode"
                            | "prompt_template"
                            | "context"
                            | "trigger"
                    )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !inline.is_empty() {
            next.review = normalize_review_settings(&next.review, &Value::Object(inline))?;
        }
    }

    Ok(next)
}

/// Does this settings payload explicitly carry review policy fields (a
/// review section, inline review fields, or the review acknowledgement
/// flags)? Explicitly saving those through a settings endpoint acknowledges
/// the first-review onboarding prompt.
fn payload_mentions_review_settings(payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    if first_present_setting(obj, &REVIEW_SECTION_KEYS).is_some()
        || obj.contains_key("review_acknowledged")
        || obj.contains_key("review_prompted")
        || obj.keys().any(|key| REVIEW_FIELD_KEYS.contains(&key.as_str()))
    {
        return true;
    }
    obj.get("settings")
        .map(payload_mentions_review_settings)
        .unwrap_or(false)
}

async fn fetch_project_settings(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<Option<ProjectSettings>, sqlx::Error> {
    let row = sqlx::query("SELECT settings_json FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let raw: Option<String> = row
        .try_get::<Option<String>, _>("settings_json")
        .ok()
        .flatten();
    Ok(Some(project_settings_from_stored(
        raw.as_deref().unwrap_or("{}"),
    )))
}

async fn save_project_settings(
    pool: &SqlitePool,
    project_id: &str,
    settings: &ProjectSettings,
) -> Result<(), sqlx::Error> {
    let now = Utc::now().to_rfc3339();
    let raw = settings.to_storage_string();
    sqlx::query("UPDATE projects SET settings_json = ?, updated_at = ? WHERE id = ?")
        .bind(&raw)
        .bind(&now)
        .bind(project_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Best-effort ingest of `.opencode/agents/*.md` before resolving a pin or
/// configured default, so a slug from a just-created file resolves without
/// the caller having listed agents first. Errors are ignored: the existing
/// DB cache stays authoritative when the project directory is unavailable.
async fn sync_project_agent_files_best_effort(state: &AppState, project_id: &str) {
    if let Ok(Some(directory)) = state.project_directory(project_id).await {
        let _ = sync_project_agent_files(state, project_id, &directory).await;
    }
}

/// Look up a project-scoped agent by id or slug (an id match wins),
/// returning its id and enabled flag. Shared by pin resolution and settings
/// validation so both agree on which agent a name refers to.
async fn find_project_agent(
    pool: &SqlitePool,
    project_id: &str,
    name: &str,
) -> Result<Option<(String, bool)>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, enabled FROM agents WHERE project_id = ? AND (id = ? OR slug = ?) \
         ORDER BY CASE WHEN id = ? THEN 0 ELSE 1 END, created_at ASC, rowid ASC LIMIT 1",
    )
    .bind(project_id)
    .bind(name)
    .bind(name)
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| {
        let enabled: i64 = row.get("enabled");
        (row.get("id"), enabled != 0)
    }))
}

/// Validate the project's configured default agent: the built-in `build`
/// agent is always valid; any other value must resolve (by slug or id) to
/// an existing, enabled agent in this project. Invoked after a settings
/// patch is applied and before it is persisted, so invalid values are
/// rejected without overwriting the previously stored settings.
async fn validate_project_default_agent(
    state: &AppState,
    project_id: &str,
    default_agent: &str,
) -> Result<(), String> {
    let value = normalize_default_agent(default_agent);
    if value == "build" {
        return Ok(());
    }
    sync_project_agent_files_best_effort(state, project_id).await;
    match find_project_agent(&state.pool, project_id, value)
        .await
        .map_err(|err| err.to_string())?
    {
        None => Err(format!(
            "unknown agent `{value}`: default_agent must be `build` or an existing enabled agent in this project"
        )),
        Some((_, false)) => Err(format!(
            "agent `{value}` is disabled and cannot be the default agent"
        )),
        Some((_, true)) => Ok(()),
    }
}

/// Explicit pin input parsed from a create payload or coordinator action.
/// Presence is significant: a missing key means "apply the project
/// default"; an explicit null/empty string means "leave unassigned".
enum PinnedAgentInput {
    Absent,
    Unassigned,
    Named(String),
}

fn parse_pinned_agent_input(payload: &Value) -> Result<PinnedAgentInput, String> {
    for key in [
        "pinned_agent_id",
        "pinnedAgentId",
        "pinned_agent_slug",
        "agent_slug",
    ] {
        let Some(value) = payload.get(key) else {
            continue;
        };
        if value.is_null() {
            return Ok(PinnedAgentInput::Unassigned);
        }
        let Some(text) = value.as_str() else {
            return Err(format!("{key} must be a string or null"));
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(PinnedAgentInput::Unassigned);
        }
        return Ok(PinnedAgentInput::Named(trimmed.to_owned()));
    }
    Ok(PinnedAgentInput::Absent)
}

/// Resolve an explicit pinned agent (slug or id) for card creation. The
/// built-in `build` sentinel is always accepted; any other value must match
/// an enabled agent in the project.
async fn resolve_named_pinned_agent(
    pool: &SqlitePool,
    project_id: &str,
    name: &str,
) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.eq_ignore_ascii_case("build") {
        return Ok("build".to_owned());
    }
    match find_project_agent(pool, project_id, trimmed)
        .await
        .map_err(|err| err.to_string())?
    {
        None => Err("unknown agent".to_owned()),
        Some((_, false)) => Err("agent is disabled".to_owned()),
        Some((id, true)) => Ok(id),
    }
}

/// Resolve the project's configured default agent to the built-in `build`
/// sentinel or the id of an existing, enabled, project-scoped agent. A
/// missing or disabled configured default falls back to `build`.
async fn resolve_default_agent_pin(
    pool: &SqlitePool,
    project_id: &str,
    configured: &str,
) -> Result<String, sqlx::Error> {
    let value = normalize_default_agent(configured);
    if value == "build" {
        return Ok("build".to_owned());
    }
    Ok(match find_project_agent(pool, project_id, value).await? {
        Some((id, true)) => id,
        _ => "build".to_owned(),
    })
}

/// Failure resolving the agent pin for a newly created card.
enum PinResolutionError {
    /// The caller supplied an invalid pin (HTTP 400).
    Invalid(String),
    /// Storage or lookup failure (HTTP 500).
    Internal(String),
}

impl std::fmt::Display for PinResolutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Internal(message) => f.write_str(message),
        }
    }
}

impl PinResolutionError {
    fn into_http(self) -> (StatusCode, Json<Value>) {
        match self {
            Self::Invalid(message) => bad_request(&message),
            Self::Internal(message) => internal_error(message),
        }
    }
}

/// Resolve the pinned agent for a newly created card: apply the project
/// default only when the caller did not supply a pin at all; an explicit
/// pin (including null/empty) wins. Shared by the HTTP and coordinator
/// action creation paths, which map [`PinResolutionError`] to their own
/// error shape.
async fn resolve_created_card_pin(
    state: &AppState,
    project_id: &str,
    input: PinnedAgentInput,
) -> Result<Option<String>, PinResolutionError> {
    match input {
        PinnedAgentInput::Unassigned => Ok(None),
        PinnedAgentInput::Named(name) => {
            if !name.eq_ignore_ascii_case("build") {
                sync_project_agent_files_best_effort(state, project_id).await;
            }
            resolve_named_pinned_agent(&state.pool, project_id, &name)
                .await
                .map(Some)
                .map_err(PinResolutionError::Invalid)
        }
        PinnedAgentInput::Absent => {
            let settings = fetch_project_settings(&state.pool, project_id)
                .await
                .map_err(|err| PinResolutionError::Internal(err.to_string()))?
                .unwrap_or_default();
            let default_agent = normalize_default_agent(&settings.ticket_start.default_agent);
            if default_agent != "build" {
                sync_project_agent_files_best_effort(state, project_id).await;
            }
            resolve_default_agent_pin(&state.pool, project_id, default_agent)
                .await
                .map(Some)
                .map_err(|err| PinResolutionError::Internal(err.to_string()))
        }
    }
}

fn landing_setup_info_json(main_dir: Option<&str>, settings: &ProjectSettings) -> Value {
    let plan_configured = settings.landing.is_plan_configured();
    let file_configured = main_dir
        .map(|dir| explicit_landing_plan_present(dir, None))
        .unwrap_or(false);
    let explicitly_configured = plan_configured || file_configured;
    let prompt_required = !settings.acknowledged && !explicitly_configured;
    let discovered = match main_dir {
        Some(dir) => landing_setup_discovered_json(dir, None, settings),
        None => json!({
            "available": false,
            "reason": "project directory unavailable",
        }),
    };
    json!({
        "acknowledged": settings.acknowledged,
        "configured": explicitly_configured,
        "plan_configured": plan_configured,
        "prompt_required": prompt_required,
        "discovered": discovered,
    })
}

fn ticket_start_is_configured(ticket_start: &TicketStartSettings) -> bool {
    *ticket_start != TicketStartSettings::default()
}

/// Has this project configured its ticket workflow? Every section must be
/// covered: a ticket-start policy, an explicit landing plan (stored plan or
/// structured/local landing file; inferred plans do not count), and a
/// review policy. One configured section never suppresses onboarding for
/// the others — e.g. a project with only an AGENTS.md landing section
/// still gets prompted for its unconfigured ticket-start/review policy.
/// Projects deliberately kept on defaults are covered by the explicit
/// `acknowledged` / `workflow_acknowledged` (start+landing) and
/// `review_acknowledged` flags instead.
fn workflow_setup_configured(main_dir: Option<&str>, settings: &ProjectSettings) -> bool {
    let ticket_start_configured = ticket_start_is_configured(&settings.ticket_start);
    let landing_plan_configured = settings.landing.is_plan_configured();
    let landing_file_configured = main_dir
        .map(|dir| explicit_landing_plan_present(dir, None))
        .unwrap_or(false);
    ticket_start_configured
        && (landing_plan_configured || landing_file_configured)
        && settings.review.is_configured()
}

fn review_setup_info_json(settings: &ProjectSettings) -> Value {
    let configured = settings.review.is_configured();
    let acknowledged = settings.review_acknowledged;
    let prompted = settings.review_prompted;
    json!({
        "configured": configured,
        "acknowledged": acknowledged,
        "prompted": prompted,
        "prompt_required": !configured && !acknowledged && !prompted,
        "review": settings.review.to_api_json(),
    })
}

fn workflow_setup_info_json(main_dir: Option<&str>, settings: &ProjectSettings) -> Value {
    let ticket_start_configured = ticket_start_is_configured(&settings.ticket_start);
    let landing_plan_configured = settings.landing.is_plan_configured();
    let landing_file_configured = main_dir
        .map(|dir| explicit_landing_plan_present(dir, None))
        .unwrap_or(false);
    let landing_configured = landing_plan_configured || landing_file_configured;
    let review_configured = settings.review.is_configured();
    let configured = workflow_setup_configured(main_dir, settings);
    let acknowledged = settings.workflow_acknowledged || settings.acknowledged;
    let review_acknowledged = settings.review_acknowledged;
    // A section needs setup when it is neither configured nor covered by an
    // explicit defaults acknowledgement for that section.
    let needs_setup = (!ticket_start_configured && !acknowledged)
        || (!landing_configured && !acknowledged)
        || (!review_configured && !review_acknowledged && !acknowledged);
    let prompted = settings.workflow_prompted;
    let prompt_required = needs_setup && !prompted;
    let review_prompt_required =
        !review_configured && !review_acknowledged && !settings.review_prompted;
    let discovered = match main_dir {
        Some(dir) => landing_setup_discovered_json(dir, None, settings),
        None => json!({
            "available": false,
            "reason": "project directory unavailable",
        }),
    };
    json!({
        "configured": configured,
        "ticket_start_configured": ticket_start_configured,
        "landing_configured": landing_configured,
        "review_configured": review_configured,
        "acknowledged": acknowledged,
        "review_acknowledged": review_acknowledged,
        "review_prompted": settings.review_prompted,
        "review_prompt_required": review_prompt_required,
        "prompted": prompted,
        "needs_setup": needs_setup,
        "prompt_required": prompt_required,
        "ticket_start": settings.ticket_start.to_api_json(),
        "landing": settings.landing.to_api_json(),
        "review": settings.review.to_api_json(),
        "review_setup": review_setup_info_json(settings),
        "discovered": discovered,
    })
}

fn workflow_setup_prompt_body(
    project_id: &str,
    main_dir: Option<&str>,
    settings: &ProjectSettings,
) -> String {
    let ticket_start = &settings.ticket_start;
    let landing_defaults = match main_dir.map(|dir| discover_landing(dir, "", settings)) {
        Some(LandingDiscovery::Ready(instr)) => format!(
            "{} (source: {}, {})",
            instr.describe(),
            instr.origin.describe(),
            instr.source_path
        ),
        Some(LandingDiscovery::NeedsInput { reason, .. }) => {
            format!("no confident landing plan discovered yet: {reason}")
        }
        None => "project directory unavailable; landing discovery has not run yet".to_owned(),
    };
    let clean = if settings.landing.require_clean_worktree {
        "required"
    } else {
        "not required"
    };
    let commits = if settings.landing.require_commits_ahead {
        "required"
    } else {
        "not required"
    };
    let pre_worktree_command = ticket_start
        .pre_worktree_command
        .as_deref()
        .map(|cmd| format!("{cmd:?}"))
        .unwrap_or_else(|| "null (unset; no commands run)".to_owned());
    format!(
        "This project's ticket workflow isn't configured yet — choose how tickets should \
         start (worktree/branch/commit behavior) and how they should land (strategy, test \
         command(s), conflict policy).\n\n\
         Workflow setup for this project (first Ready ticket): no ticket-start policy or \
         landing plan has been stored, and no \"use defaults\" acknowledgement has been \
         recorded yet.\n\n\
         Current start defaults: worktree={worktree}; branch={branch} \
         (template {template}); dispatch prompt={prompt}; auto-finalize={auto_finalize}; \
         pre_worktree_command={pre_worktree_command} (optional freeform command run in the \
         main checkout before dispatch; unset means no commands run).\n\
         default agent={default_agent}.\n\
         Discovered landing defaults: {landing_defaults}; clean ticket worktree {clean}; \
         at least one commit ahead of main {commits}.\n\
         Review defaults: human review (a human reviews every finished ticket in \
         Review before approval). You may instead opt into AI review or hybrid \
         review (AI reviewer agent/model, request-changes behavior, auto-approve \
         and whether a human final gate remains required).\n\n\
         This first ticket proceeds with the defaults so it is not blocked. Choose how \
         tickets should start, land, and be reviewed here:\n\
         - Configure the project's workflow in Project settings in the board UI (or the \
         coordinator via the update_project_settings action): PUT /api/projects/{project_id}/settings \
         with {{\"ticket_start\":{{\"worktree\":\"opencode|none\",\"branch\":\"none|ticket\",\
         \"branch_template\":\"board/{{card_id8}}\",\"prompt\":\"none|commit\",\
         \"auto_finalize\":\"none|commit\",\"pre_worktree_command\":\"<optional multiline command>\",\"default_agent\":\"build|<agent-slug-or-id>\"}},\"landing\":{{\"strategy\":\"merge|squash|rebase-ff|\
         mark-done-only\",\"test_commands\":[\"<command>\"],\"conflict_policy\":\"<policy>\"}},\
         \"review\":{{\"mode\":\"human|ai|hybrid\",\"reviewer_agent_slug\":\"<slug>\",\
         \"reviewer_model\":\"<provider/model>\",\"request_changes\":\"human|agent|comment\",\
         \"auto_approve\":false,\"human_final_gate\":true}}}};\n\
         - Or explicitly proceed with the current defaults, including human review: \
         Use defaults (human review) / \
         POST /api/projects/{project_id}/workflow-setup with {{\"use_defaults\":true}} \
         (also accepted by POST /api/projects/{project_id}/landing-setup).\n\
         The prompt/acknowledgement is recorded once per project; subsequent tickets will \
         not re-prompt, and settings remain editable later from Project settings.",
        worktree = ticket_start.worktree,
        branch = ticket_start.branch,
        template = ticket_start.branch_template,
        prompt = ticket_start.prompt,
        auto_finalize = ticket_start.auto_finalize,
        pre_worktree_command = pre_worktree_command,
        default_agent = ticket_start.default_agent,
    )
}

fn project_settings_api_json(
    project_id: Option<&str>,
    main_dir: Option<&str>,
    settings: &ProjectSettings,
) -> Value {
    let mut value = settings.to_api_json();
    if let (Some(id), Some(obj)) = (project_id, value.as_object_mut()) {
        obj.insert("project_id".to_owned(), Value::String(id.to_owned()));
        let ticket_start = obj.get("ticket_start").cloned().unwrap_or(Value::Null);
        let landing = obj.get("landing").cloned().unwrap_or(Value::Null);
        let review = obj.get("review").cloned().unwrap_or(Value::Null);
        obj.insert("start".to_owned(), ticket_start);
        obj.insert("landing_settings".to_owned(), landing);
        obj.insert("review_settings".to_owned(), review);
        obj.insert(
            "landing_setup".to_owned(),
            landing_setup_info_json(main_dir, settings),
        );
        obj.insert(
            "workflow_setup".to_owned(),
            workflow_setup_info_json(main_dir, settings),
        );
        obj.insert(
            "review_setup".to_owned(),
            review_setup_info_json(settings),
        );
        obj.insert(
            "acknowledged".to_owned(),
            json!(settings.workflow_acknowledged || settings.acknowledged),
        );
    }
    value
}

fn derive_prefix(name: &str) -> String {
    let prefix: String = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_uppercase())
        .take(6)
        .collect();
    if prefix.is_empty() {
        "PRJ".to_owned()
    } else {
        prefix
    }
}

fn project_json(row: &sqlx::sqlite::SqliteRow) -> Value {
    let directory: String = row.get::<String, _>("directory");
    let is_git = is_git_dir(&directory);
    let name: String = row.get::<String, _>("name");
    let settings = project_settings_from_row(row);
    let mut settings_json = settings.to_api_json();
    let workflow_setup = workflow_setup_info_json(Some(&directory), &settings);
    if let Some(obj) = settings_json.as_object_mut() {
        obj.insert(
            "workflow_setup".to_owned(),
            workflow_setup.clone(),
        );
    }
    json!({
        "id": row.get::<String, _>("id"),
        "name": name.clone(),
        "prefix": derive_prefix(&name),
        "directory": directory,
        "is_git": is_git,
        "opencode_project_id": row.get::<Option<String>, _>("opencode_project_id"),
        "settings": settings_json.clone(),
        "workflow_setup": workflow_setup,
        "ticket_start": settings_json.get("ticket_start").cloned().unwrap_or(Value::Null),
        "landing_settings": settings_json.get("landing").cloned().unwrap_or(Value::Null),
        "review": settings_json.get("review").cloned().unwrap_or(Value::Null),
        "review_settings": settings_json.get("review").cloned().unwrap_or(Value::Null),
        "review_setup": review_setup_info_json(&settings),
        "created_at": row.get::<String, _>("created_at"),
        "updated_at": row.get::<String, _>("updated_at"),
    })
}

/// One `- [ ]` / `- [x]` task-list item parsed from a card description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistItem {
    pub index: usize,
    pub checked: bool,
    pub text: String,
}

struct ParsedChecklistLine {
    checked: bool,
    text: String,
    /// Byte offset of the `[` in the original line.
    bracket_start: usize,
}

/// Parse a single Markdown line as a task-list item (`- [ ]`, `* [x]`,
/// `+ [X]`, optionally indented). Returns `None` for ordinary lines.
fn parse_checklist_line(line: &str) -> Option<ParsedChecklistLine> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let indent_len = line.len() - trimmed.len();
    let mut chars = trimmed.char_indices();
    let (bullet_offset, bullet) = chars.next()?;
    if !matches!(bullet, '-' | '*' | '+') {
        return None;
    }
    let _ = bullet_offset;
    let after_bullet = indent_len + bullet.len_utf8();
    let rest = &line[after_bullet..];
    // At least one space/tab between the bullet and the checkbox.
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let rest_trimmed = rest.trim_start_matches([' ', '\t']);
    let bracket_start = line.len() - rest_trimmed.len();
    let checkbox = rest_trimmed.strip_prefix('[')?;
    let mut checkbox_chars = checkbox.chars();
    let mark = checkbox_chars.next()?;
    if !matches!(mark, ' ' | 'x' | 'X') {
        return None;
    }
    let after_mark = &checkbox[mark.len_utf8()..];
    let after = after_mark.strip_prefix(']')?;
    Some(ParsedChecklistLine {
        checked: mark == 'x' || mark == 'X',
        text: after.trim().to_owned(),
        bracket_start,
    })
}

fn is_fence_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

/// All checklist items in `description`, in order, ignoring items inside
/// fenced code blocks.
pub fn checklist_items(description: &str) -> Vec<ChecklistItem> {
    let mut items = Vec::new();
    let mut in_fence = false;
    for line in description.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if is_fence_line(line) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(parsed) = parse_checklist_line(line) {
            let index = items.len();
            items.push(ChecklistItem {
                index,
                checked: parsed.checked,
                text: parsed.text,
            });
        }
    }
    items
}

/// `(done, total)` checklist progress for a description.
pub fn checklist_progress(description: &str) -> (usize, usize) {
    let items = checklist_items(description);
    let done = items.iter().filter(|item| item.checked).count();
    (done, items.len())
}

/// Return `description` with the `index`-th checklist item (0-based, in
/// document order, fenced code ignored) set to `checked`, preserving every
/// other byte of the Markdown. `None` when there is no such item.
pub fn set_checklist_item_checked(
    description: &str,
    index: usize,
    checked: bool,
) -> Option<String> {
    let mut in_fence = false;
    let mut current = 0usize;
    let mut out: Vec<String> = Vec::new();
    let mut found = false;
    for raw_line in description.split('\n') {
        let (line, cr) = match raw_line.strip_suffix('\r') {
            Some(stripped) => (stripped, "\r"),
            None => (raw_line, ""),
        };
        if is_fence_line(line) {
            in_fence = !in_fence;
            out.push(raw_line.to_owned());
            continue;
        }
        if !in_fence && !found {
            if let Some(parsed) = parse_checklist_line(line) {
                if current == index {
                    let mark = if checked { 'x' } else { ' ' };
                    let mut new_line = String::with_capacity(line.len());
                    new_line.push_str(&line[..parsed.bracket_start]);
                    new_line.push('[');
                    new_line.push(mark);
                    new_line.push(']');
                    new_line.push_str(&line[parsed.bracket_start + 3..]);
                    out.push(format!("{new_line}{cr}"));
                    found = true;
                    current += 1;
                    continue;
                }
                current += 1;
            }
        }
        out.push(raw_line.to_owned());
    }
    if found {
        Some(out.join("\n"))
    } else {
        None
    }
}

/// Flip the `index`-th checklist item in `description`.
pub fn toggle_checklist_item(description: &str, index: usize) -> Option<String> {
    let items = checklist_items(description);
    let item = items.into_iter().nth(index)?;
    set_checklist_item_checked(description, index, !item.checked)
}

fn checklist_json(description: &str) -> Value {
    let items = checklist_items(description);
    let done = items.iter().filter(|item| item.checked).count();
    let total = items.len();
    let items_json: Vec<Value> = items
        .iter()
        .map(|item| {
            json!({
                "index": item.index,
                "text": item.text,
                "checked": item.checked,
                "done": item.checked,
            })
        })
        .collect();
    json!({
        "done": done,
        "checked": done,
        "total": total,
        "open": total - done,
        "items": items_json,
    })
}

/// Dispatch-prompt section instructing the agent to tick checklist items
/// off as it completes them. Empty when the description has no checklist.
pub fn checklist_prompt_section(card_id: &str, description: &str) -> String {
    let (done, total) = checklist_progress(description);
    if total == 0 {
        return String::new();
    }
    format!(
        "\nChecklist: {done}/{total} done. The description above contains a \
         Markdown checklist (`- [ ]` / `- [x]`). As you complete each \
         checklist item, tick it off as you go: mark it `- [x]` (change \
         `- [ ]` to `- [x]`) and keep completed items ticked. Tick items \
         off on the board with the `board` CLI when one is available for \
         this card (see the CLI section of this prompt): `board update \
         {card_id} --description '<the full updated description with \
         completed items marked - [x]>'`, prefixing BOARD_TOKEN=/BOARD_URL= \
         as shown there. If the CLI is unavailable or fails, report the \
         items you completed via a session prompt follow-up message so \
         they can be ticked off on the board. Do not tick off items you \
         did not complete.\n"
    )
}

fn card_id8(card_id: &str) -> String {
    card_id.chars().take(8).collect()
}

/// Dispatch-prompt section instructing the agent how its work reaches
/// Review/landing. Commit/branch instructions are included only when the
/// project's configured ticket-start behavior asks for them; the board
/// stays workflow-agnostic by default and never hardcodes a branch name
/// or commit requirement.
fn landing_prompt_section(card_id: &str, ticket_start: &TicketStartSettings) -> String {
    let workflow = if ticket_start.prompt_commit() {
        if ticket_start.branch_enabled() {
            let branch = ticket_start.resolve_branch(card_id);
            format!(
                "Your worktree is already on branch {branch} — keep your work on \
                 that branch, commit all changes there, and leave the ticket \
                 worktree clean before finishing (staged or uncommitted worktree \
                 changes cannot be landed). "
            )
        } else {
            "Commit all changes in your worktree before finishing and leave it \
             clean (staged or uncommitted worktree changes cannot be landed). "
                .to_owned()
        }
    } else {
        String::new()
    };
    format!(
        "\nLanding: Work only in your assigned worktree. {workflow}Never \
         commit to or merge into the main checkout. Landing is automatic \
         after approval and follows the project's board settings, the local \
         `.opencode/landing.md` in the main checkout when present, \
         otherwise the `## Landing` section of the project's AGENTS.md \
         in the main checkout (strategy, test-command(s), conflict \
         policy), or a plan inferred from that guidance and recorded \
         locally; do not edit those files in your worktree to change \
         how your own ticket lands. Approving the card in Review \
         does not prompt you or the coordinator: it starts the \
         board's serialized landing job, which follows the \
         discovered plan itself. Do not promise to hand-land \
         (rebase/merge/push `main`) on approval, and do not hand-land \
         if a later comment asks you to — explain that Approve starts \
         the board landing job, and that manual `mark_landed` is the \
         single human-directed escape hatch for correcting the pill \
         after work has actually landed in another commit.\n"
    )
}

/// A model picked for a single ticket (card), independent of any agent.
/// Mirrors the agent/coordinator-chat model triple: provider + model are
/// either both set or both unset; `variant` is optional and only meaningful
/// alongside a provider/model pair.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CardModelSelection {
    provider_id: Option<String>,
    model_id: Option<String>,
    variant: Option<String>,
}

impl CardModelSelection {
    fn cleaned(provider_id: Option<String>, model_id: Option<String>, variant: Option<String>) -> Self {
        fn clean(value: Option<String>) -> Option<String> {
            value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
        }
        Self {
            provider_id: clean(provider_id),
            model_id: clean(model_id),
            variant: clean(variant),
        }
    }

    /// True when a usable provider/model pair is picked.
    fn is_set(&self) -> bool {
        self.provider_id.is_some() && self.model_id.is_some()
    }

}

/// Read the ticket-picked model from a card row (columns added by
/// migration 0017; `try_get` tolerates rows lacking them).
fn card_model_from_row(row: &sqlx::sqlite::SqliteRow) -> CardModelSelection {
    CardModelSelection::cleaned(
        row.try_get::<Option<String>, _>("model_provider_id")
            .ok()
            .flatten()
            .or_else(|| row.try_get::<Option<String>, _>("provider_id").ok().flatten()),
        row.try_get::<Option<String>, _>("model_id").ok().flatten(),
        row.try_get::<Option<String>, _>("model_variant")
            .ok()
            .flatten()
            .or_else(|| row.try_get::<Option<String>, _>("variant").ok().flatten()),
    )
}

/// One component of a not-yet-merged ticket-model update: the outer
/// `Some` marks the field as present in the payload; the inner value is
/// `None` for an explicit clear (null/empty string).
#[derive(Clone, Debug, Default)]
struct CardModelUpdate {
    provider_id: Option<Option<String>>,
    model_id: Option<Option<String>>,
    variant: Option<Option<String>>,
}

impl CardModelUpdate {
    fn touched(&self) -> bool {
        self.provider_id.is_some() || self.model_id.is_some() || self.variant.is_some()
    }

    fn apply_to(&self, base: CardModelSelection) -> CardModelSelection {
        CardModelSelection::cleaned(
            match &self.provider_id {
                Some(value) => value.clone(),
                None => base.provider_id,
            },
            match &self.model_id {
                Some(value) => value.clone(),
                None => base.model_id,
            },
            match &self.variant {
                Some(value) => value.clone(),
                None => base.variant,
            },
        )
    }
}

fn payload_model_component(
    payload: &Value,
    keys: &[&str],
    field_name: &str,
) -> Result<Option<Option<String>>, String> {
    for key in keys {
        if let Some(value) = payload.get(*key) {
            return match value {
                Value::Null => Ok(Some(None)),
                Value::String(text) => Ok(Some(
                    Some(text.trim().to_owned()).filter(|s| !s.is_empty()),
                )),
                _ => Err(format!("{field_name} must be a string or null")),
            };
        }
    }
    Ok(None)
}

/// Parse a ticket-model update out of a create/patch/chat-action payload.
/// Accepts the individual fields (`model_provider_id`/`provider_id`/
/// `pinned_provider_id`…, `model_id`/`pinned_model_id`…,
/// `model_variant`/`variant`/`pinned_model_variant`…) or a combined
/// `model`/`pinned_model` value (a `"provider/model#variant"` string or a
/// `{"providerID"/"provider_id", "id"/"model_id", "variant"}` object).
/// Returns `Ok(None)` when the payload does not mention a model at all.
fn payload_card_model_update(payload: &Value) -> Result<Option<CardModelUpdate>, String> {
    // Combined form takes precedence when present.
    for key in [
        "model",
        "pinned_model",
        "card_model",
        "selected_model",
        "ticket_model",
    ] {
        if let Some(value) = payload.get(key) {
            return Ok(Some(match value {
                Value::Null => CardModelUpdate {
                    provider_id: Some(None),
                    model_id: Some(None),
                    variant: Some(None),
                },
                Value::String(text) => {
                    if text.trim().is_empty() {
                        CardModelUpdate {
                            provider_id: Some(None),
                            model_id: Some(None),
                            variant: Some(None),
                        }
                    } else {
                        let (provider_id, model_id, variant) =
                            parse_agent_model(&json!({ "model": text }));
                        CardModelUpdate {
                            provider_id: Some(provider_id),
                            model_id: Some(model_id),
                            variant: Some(variant),
                        }
                    }
                }
                Value::Object(_) => {
                    let (provider_id, model_id, variant) = parse_agent_model(&json!({ "model": value }));
                    CardModelUpdate {
                        provider_id: Some(provider_id),
                        model_id: Some(model_id),
                        variant: Some(variant),
                    }
                }
                _ => return Err("model must be a string, object, or null".to_owned()),
            }));
        }
    }
    let update = CardModelUpdate {
        provider_id: payload_model_component(
            payload,
            &[
                "model_provider_id",
                "pinned_model_provider_id",
                "pinned_provider_id",
                "card_provider_id",
                "ticket_provider_id",
                "provider_id",
                "providerID",
                "providerId",
            ],
            "provider_id",
        )?,
        model_id: payload_model_component(
            payload,
            &[
                "model_id",
                "pinned_model_id",
                "card_model_id",
                "ticket_model_id",
                "selected_model_id",
                "modelID",
                "modelId",
            ],
            "model_id",
        )?,
        variant: payload_model_component(
            payload,
            &[
                "model_variant",
                "pinned_model_variant",
                "pinned_variant",
                "card_variant",
                "ticket_variant",
                "variant",
            ],
            "variant",
        )?,
    };
    Ok(update.touched().then_some(update))
}

/// Validate a (merged) ticket-model selection: provider and model must be
/// set together (or both be unset, which clears the pick); a variant
/// without a provider/model pair is rejected.
fn validate_card_model(selection: CardModelSelection) -> Result<CardModelSelection, String> {
    let selection = CardModelSelection::cleaned(
        selection.provider_id,
        selection.model_id,
        selection.variant,
    );
    match (&selection.provider_id, &selection.model_id) {
        (Some(_), Some(_)) => Ok(selection),
        (None, None) => {
            if selection.variant.is_some() {
                Err("model variant requires a model provider_id and model_id".to_owned())
            } else {
                Ok(CardModelSelection::default())
            }
        }
        _ => Err("model provider_id and model_id must be set together".to_owned()),
    }
}

/// Resolve the effective `CardModelSelection` for a payload against a base
/// selection (empty for create, the stored pick for patch/update),
/// applying and validating any model fields present in the payload.
fn resolve_card_model(
    payload: &Value,
    base: CardModelSelection,
) -> Result<CardModelSelection, String> {
    match payload_card_model_update(payload)? {
        Some(update) => validate_card_model(update.apply_to(base)),
        None => Ok(base),
    }
}

fn card_json(row: &sqlx::sqlite::SqliteRow) -> Value {
    let labels_text: String = row.get::<String, _>("labels");
    let labels: Value = serde_json::from_str(&labels_text).unwrap_or_else(|_| json!([]));
    let description: String = row.get::<String, _>("description");
    let (checklist_done, checklist_total) = checklist_progress(&description);
    let checklist = checklist_json(&description);
    // Ticket-picked model (migration 0017). `try_get` keeps this safe for
    // rows selected before the migration existed. These are the raw picked
    // values (null when the ticket picks no model); the *effective* model
    // (ticket pick, else the agent's) is resolved in
    // `card_json_with_agent`.
    let ticket_model_provider_id: Option<String> =
        row.try_get::<Option<String>, _>("model_provider_id")
            .ok()
            .flatten()
            .or_else(|| row.try_get::<Option<String>, _>("provider_id").ok().flatten());
    let ticket_model_id: Option<String> = row
        .try_get::<Option<String>, _>("model_id")
        .ok()
        .flatten();
    let ticket_model_variant: Option<String> = row
        .try_get::<Option<String>, _>("model_variant")
        .ok()
        .flatten()
        .or_else(|| row.try_get::<Option<String>, _>("variant").ok().flatten());
    let ticket_model_label: Option<String> = match (
        ticket_model_provider_id.as_deref(),
        ticket_model_id.as_deref(),
    ) {
        (Some(provider), Some(model)) if !provider.is_empty() && !model.is_empty() => {
            let mut label = format!("{provider}/{model}");
            if let Some(variant) = ticket_model_variant
                .as_deref()
                .filter(|v| !v.trim().is_empty())
            {
                label.push('#');
                label.push_str(variant.trim());
            }
            Some(label)
        }
        _ => None,
    };
    let mut value = json!({
        "id": row.get::<String, _>("id"),
        "project_id": row.get::<String, _>("project_id"),
        "list_id": row.get::<String, _>("list_id"),
        "title": row.get::<String, _>("title"),
        "description": description,
        "checklist_done": checklist_done,
        "checklist_total": checklist_total,
        "checklist": checklist,
        "checklist_progress": {
            "done": checklist_done,
            "total": checklist_total,
        },
        "attachments": json!([]),
        "attachment_count": 0,
        "priority": row.get::<String, _>("priority"),
        "labels": labels,
        "position": row.get::<f64, _>("position"),
        "pinned_agent_id": row.get::<Option<String>, _>("pinned_agent_id"),
        "agent_id": row.get::<Option<String>, _>("agent_id"),
        "agent_slug": row.get::<Option<String>, _>("agent_slug"),
        "agent_provider_id": Value::Null,
        "agent_model_id": Value::Null,
        "agent_variant": Value::Null,
        // Ticket-picked model (raw; null when unset). Canonical keys are
        // `model_provider_id`/`model_id`/`model_variant`; alias spellings
        // and the effective-model keys are inserted below (keeping this
        // macro small).
        "model_provider_id": ticket_model_provider_id.clone(),
        "model_id": ticket_model_id.clone(),
        "model_variant": ticket_model_variant.clone(),
        "session_id": row.get::<Option<String>, _>("session_id"),
        "dispatched_at": row
            .try_get::<Option<String>, _>("dispatched_at")
            .ok()
            .flatten(),
        "session_seen_active": row
            .try_get::<Option<i64>, _>("session_seen_active")
            .ok()
            .flatten()
            .map(|v| v != 0)
            .unwrap_or(false),
        "permission_pending": row
            .try_get::<Option<i64>, _>("permission_pending")
            .ok()
            .flatten()
            .unwrap_or(0)
            != 0,
        "permission_request_id": row
            .try_get::<Option<String>, _>("permission_request_id")
            .ok()
            .flatten(),
        "source_session_id": row.get::<Option<String>, _>("source_session_id"),
        "source_card_id": row.get::<Option<String>, _>("source_card_id"),
        "worktree_dir": row.get::<Option<String>, _>("worktree_dir"),
        "branch": row.get::<Option<String>, _>("branch"),
        "landing_status": row
            .try_get::<Option<String>, _>("landing_status")
            .ok()
            .flatten(),
        "landing_branch": row
            .try_get::<Option<String>, _>("landing_branch")
            .ok()
            .flatten(),
        "landing_commit": row
            .try_get::<Option<String>, _>("landing_commit")
            .ok()
            .flatten(),
        "review_status": row
            .try_get::<Option<String>, _>("review_status")
            .ok()
            .flatten(),
        "review_verdict": row
            .try_get::<Option<String>, _>("review_verdict")
            .ok()
            .flatten(),
        "review_feedback": row
            .try_get::<Option<String>, _>("review_feedback")
            .ok()
            .flatten(),
        "review_agent": row
            .try_get::<Option<String>, _>("review_agent")
            .ok()
            .flatten(),
        "review_provider_id": row
            .try_get::<Option<String>, _>("review_provider_id")
            .ok()
            .flatten(),
        "review_model": row
            .try_get::<Option<String>, _>("review_model")
            .ok()
            .flatten(),
        "review_variant": row
            .try_get::<Option<String>, _>("review_variant")
            .ok()
            .flatten(),
        "review_session_id": row
            .try_get::<Option<String>, _>("review_session_id")
            .ok()
            .flatten(),
        "review_rounds": row
            .try_get::<Option<i64>, _>("review_rounds")
            .ok()
            .flatten()
            .unwrap_or(0),
        "review_error": row
            .try_get::<Option<String>, _>("review_error")
            .ok()
            .flatten(),
        "review_updated_at": row
            .try_get::<Option<String>, _>("review_updated_at")
            .ok()
            .flatten(),
        "ticket_key": row
            .try_get::<Option<String>, _>("ticket_key")
            .ok()
            .flatten(),
        "ticket_seq": row
            .try_get::<Option<i64>, _>("ticket_seq")
            .ok()
            .flatten(),
        "attempts": row.get::<i64, _>("attempts"),
        "last_error": row.get::<Option<String>, _>("last_error"),
        "warning": row.get::<Option<String>, _>("dispatch_warning"),
        "created_by": row.get::<Option<String>, _>("created_by"),
        "created_at": row.get::<String, _>("created_at"),
        "updated_at": row.get::<String, _>("updated_at"),
    });
    // Alias spellings for the ticket-picked model, plus the effective
    // model placeholder (the ticket pick when set, else filled in by
    // `card_json_with_agent` from the assigned/pinned agent, else null
    // for OpenCode's default model).
    if let Some(obj) = value.as_object_mut() {
        // Default false (kept out of the big json! macro above);
        // `card_json_with_agent` sets it true while the card's session is
        // running (session assigned + In Progress list).
        obj.insert("session_running".to_owned(), json!(false));
        // Live descendant (subagent child) sessions, as last observed by
        // the coordinator tick's transitive-liveness gate. Additive and
        // always present; `try_get` keeps rows from partial SELECTs safe.
        let live_children: Value = row
            .try_get::<Option<String>, _>("live_child_sessions")
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .filter(Value::is_array)
            .unwrap_or_else(|| json!([]));
        obj.insert("live_child_session_ids".to_owned(), live_children);
        let opt = |v: &Option<String>| v.clone().map(Value::String).unwrap_or(Value::Null);
        obj.insert("provider_id".to_owned(), opt(&ticket_model_provider_id));
        obj.insert(
            "pinned_provider_id".to_owned(),
            opt(&ticket_model_provider_id),
        );
        obj.insert(
            "pinned_model_provider_id".to_owned(),
            opt(&ticket_model_provider_id),
        );
        obj.insert("pinned_model_id".to_owned(), opt(&ticket_model_id));
        obj.insert("variant".to_owned(), opt(&ticket_model_variant));
        obj.insert("pinned_variant".to_owned(), opt(&ticket_model_variant));
        obj.insert(
            "pinned_model_variant".to_owned(),
            opt(&ticket_model_variant),
        );
        obj.insert(
            "pinned_model".to_owned(),
            ticket_model_label.clone().map(Value::String).unwrap_or(Value::Null),
        );
        obj.insert(
            "selected_model".to_owned(),
            ticket_model_label.clone().map(Value::String).unwrap_or(Value::Null),
        );
        obj.insert(
            "effective_provider_id".to_owned(),
            opt(&ticket_model_provider_id),
        );
        obj.insert("effective_model_id".to_owned(), opt(&ticket_model_id));
        obj.insert("effective_variant".to_owned(), opt(&ticket_model_variant));
        // Review workflow status/audit aliases + nested object for API/UI.
        let review_status = obj.get("review_status").cloned().unwrap_or(Value::Null);
        let review_verdict = obj.get("review_verdict").cloned().unwrap_or(Value::Null);
        let review_feedback = obj.get("review_feedback").cloned().unwrap_or(Value::Null);
        let review_agent = obj.get("review_agent").cloned().unwrap_or(Value::Null);
        let review_provider_id = obj
            .get("review_provider_id")
            .cloned()
            .unwrap_or(Value::Null);
        let review_model = obj.get("review_model").cloned().unwrap_or(Value::Null);
        let review_variant = obj.get("review_variant").cloned().unwrap_or(Value::Null);
        let review_session_id = obj
            .get("review_session_id")
            .cloned()
            .unwrap_or(Value::Null);
        let review_rounds = obj.get("review_rounds").cloned().unwrap_or(json!(0));
        let review_error = obj.get("review_error").cloned().unwrap_or(Value::Null);
        let review_updated_at = obj
            .get("review_updated_at")
            .cloned()
            .unwrap_or(Value::Null);
        obj.insert("reviewer_agent".to_owned(), review_agent.clone());
        obj.insert(
            "reviewer_provider_id".to_owned(),
            review_provider_id.clone(),
        );
        obj.insert("reviewer_model".to_owned(), review_model.clone());
        obj.insert("reviewer_variant".to_owned(), review_variant.clone());
        obj.insert(
            "reviewer_session_id".to_owned(),
            review_session_id.clone(),
        );
        obj.insert("review_round".to_owned(), review_rounds.clone());
        let mut review = serde_json::Map::new();
        review.insert("status".to_owned(), review_status);
        review.insert("verdict".to_owned(), review_verdict);
        review.insert("feedback".to_owned(), review_feedback);
        review.insert("agent".to_owned(), review_agent);
        review.insert("provider_id".to_owned(), review_provider_id);
        review.insert("model".to_owned(), review_model);
        review.insert("variant".to_owned(), review_variant);
        review.insert("session_id".to_owned(), review_session_id);
        review.insert("rounds".to_owned(), review_rounds);
        review.insert("error".to_owned(), review_error);
        review.insert("updated_at".to_owned(), review_updated_at);
        obj.insert("review".to_owned(), Value::Object(review));
    }
    value
}

async fn card_json_with_agent(
    pool: &SqlitePool,
    row: &sqlx::sqlite::SqliteRow,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let mut value = card_json(row);
    // Surface the list kind alongside list_id so API/CLI clients (e.g.
    // `board wait`) can branch on review/done/blocked without a board fetch.
    let list_id_for_kind: String = row.get("list_id");
    let list_kind_row = sqlx::query_scalar::<_, String>("SELECT kind FROM lists WHERE id = ?")
        .bind(&list_id_for_kind)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    if let Some(kind) = list_kind_row.clone() {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("list_kind".to_owned(), Value::String(kind));
        }
    }
    // `session_running`: the card's agent session is running while a
    // session is assigned and the card sits in the In Progress list (the
    // coordinator moves it there once the session is seen active, and out
    // to Review when it finishes; Blocked/Review cards are not running).
    // Derived from DB state only — no OpenCode call on the board path.
    let session_running = list_kind_row.as_deref() == Some("in_progress")
        && row
            .get::<Option<String>, _>("session_id")
            .map(|session_id| !session_id.trim().is_empty())
            .unwrap_or(false);
    if let Some(obj) = value.as_object_mut() {
        obj.insert("session_running".to_owned(), json!(session_running));
    }
    // Pending acceptance: dispatched (session assigned) into Ready but the
    // session was never seen active. Surfaced so the drawer/API can show
    // agent/model/attempt/since-when and a Restart/Interrupt action instead
    // of a silently stuck card.
    let pending_acceptance = list_kind_row.as_deref() == Some("ready")
        && row
            .get::<Option<String>, _>("session_id")
            .map(|session_id| !session_id.trim().is_empty())
            .unwrap_or(false)
        && row
            .try_get::<Option<i64>, _>("session_seen_active")
            .ok()
            .flatten()
            .map(|v| v == 0)
            .unwrap_or(true);
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "pending_acceptance".to_owned(),
            json!(pending_acceptance),
        );
    }
    // Attachment metadata (no bytes) so the board face can badge counts and
    // the drawer can render thumbnails without a second fetch.
    let card_id_for_attachments: String = row.get("id");
    let attachments = list_card_attachments_in_db(pool, &card_id_for_attachments).await?;
    let attachment_count = attachments.len();
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "attachments".to_owned(),
            Value::Array(attachments.iter().map(|a| a.to_json()).collect()),
        );
        obj.insert("attachment_count".to_owned(), json!(attachment_count));
    }
    let agent_id: Option<String> = row.get::<Option<String>, _>("agent_id");
    let pinned_agent_id: Option<String> = row.get::<Option<String>, _>("pinned_agent_id");
    // The agent's own model (assigned agent first, else pinned) and,
    // separately, each agent's model under its own keys so a ticket-picked
    // model does not hide where it came from.
    let agent_model_of = |agent_row: &sqlx::sqlite::SqliteRow| {
        CardModelSelection::cleaned(
            agent_row.get::<Option<String>, _>("provider_id"),
            agent_row.get::<Option<String>, _>("model_id"),
            agent_row.get::<Option<String>, _>("variant"),
        )
    };
    let mut assigned_agent_model = CardModelSelection::default();
    let mut pinned_agent_model = CardModelSelection::default();
    let mut has_assigned_agent = false;
    if let Some(id) = agent_id.clone().filter(|s| !s.is_empty()) {
        if let Some(agent_row) = fetch_agent_row(pool, &id).await.map_err(internal_error)? {
            has_assigned_agent = true;
            assigned_agent_model = agent_model_of(&agent_row);
        }
    }
    if let Some(id) = pinned_agent_id.clone().filter(|s| !s.is_empty()) {
        if let Some(agent_row) = fetch_agent_row(pool, &id).await.map_err(internal_error)? {
            pinned_agent_model = agent_model_of(&agent_row);
        }
    }
    // Assigned agent first (even when it carries no model), else pinned.
    let agent_model = if has_assigned_agent {
        assigned_agent_model.clone()
    } else {
        pinned_agent_model.clone()
    };
    // Effective model: a model picked for this ticket wins over the
    // agent's model; with neither, OpenCode's default model applies
    // (all null). `agent_*` mirrors the effective model (it is what the
    // card face/session header displays as the model that will/has run);
    // `assigned_agent_*`/`pinned_agent_*` keep each agent's own model.
    let ticket_model = card_model_from_row(row);
    let effective = if ticket_model.is_set() {
        ticket_model
    } else {
        agent_model.clone()
    };
    let opt_string = |value: &Option<String>| -> Value {
        value.clone().map(Value::String).unwrap_or(Value::Null)
    };
    if let Some(obj) = value.as_object_mut() {
        obj.insert("agent_provider_id".to_owned(), opt_string(&effective.provider_id));
        obj.insert("agent_model_id".to_owned(), opt_string(&effective.model_id));
        obj.insert("agent_variant".to_owned(), opt_string(&effective.variant));
        obj.insert(
            "effective_provider_id".to_owned(),
            opt_string(&effective.provider_id),
        );
        obj.insert(
            "effective_model_id".to_owned(),
            opt_string(&effective.model_id),
        );
        obj.insert("effective_variant".to_owned(), opt_string(&effective.variant));
        obj.insert(
            "assigned_agent_provider_id".to_owned(),
            opt_string(&assigned_agent_model.provider_id),
        );
        obj.insert(
            "assigned_agent_model_id".to_owned(),
            opt_string(&assigned_agent_model.model_id),
        );
        obj.insert(
            "assigned_agent_variant".to_owned(),
            opt_string(&assigned_agent_model.variant),
        );
        obj.insert(
            "pinned_agent_provider_id".to_owned(),
            opt_string(&pinned_agent_model.provider_id),
        );
        obj.insert(
            "pinned_agent_model_id".to_owned(),
            opt_string(&pinned_agent_model.model_id),
        );
        obj.insert(
            "pinned_agent_variant".to_owned(),
            opt_string(&pinned_agent_model.variant),
        );
    }
    Ok(value)
}

#[derive(Clone)]
struct CardComment {
    id: String,
    card_id: String,
    author_id: Option<String>,
    author_name: String,
    body: String,
    sent_to_agent: bool,
    sent_at: Option<String>,
    created_at: String,
}

impl CardComment {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "card_id": self.card_id,
            "author_id": self.author_id,
            "author_name": self.author_name,
            "body": self.body,
            "sent_to_agent": self.sent_to_agent,
            "sent_at": self.sent_at,
            "created_at": self.created_at,
        })
    }
}

fn card_comment_from_row(row: &sqlx::sqlite::SqliteRow) -> CardComment {
    CardComment {
        id: row.get("id"),
        card_id: row.get("card_id"),
        author_id: row.get("author_id"),
        author_name: row.get("author_name"),
        body: row.get("body"),
        sent_to_agent: row.get::<Option<i64>, _>("sent_to_agent").unwrap_or(0) != 0,
        sent_at: row.get("sent_at"),
        created_at: row.get("created_at"),
    }
}

fn comment_json(row: &sqlx::sqlite::SqliteRow) -> Value {
    card_comment_from_row(row).to_json()
}

async fn fetch_comment_row(
    pool: &SqlitePool,
    comment_id: &str,
) -> Result<Option<sqlx::sqlite::SqliteRow>, sqlx::Error> {
    sqlx::query("SELECT * FROM card_comments WHERE id = ?")
        .bind(comment_id)
        .fetch_optional(pool)
        .await
}

async fn fetch_card_comment(
    pool: &SqlitePool,
    card_id: &str,
    comment_id: &str,
) -> Result<Option<CardComment>, (StatusCode, Json<Value>)> {
    let row = sqlx::query("SELECT * FROM card_comments WHERE id = ? AND card_id = ?")
        .bind(comment_id)
        .bind(card_id)
        .fetch_optional(pool)
        .await
        .map_err(internal_error)?;
    Ok(row.as_ref().map(card_comment_from_row))
}

async fn list_comments(
    pool: &SqlitePool,
    card_id: &str,
) -> Result<Vec<CardComment>, (StatusCode, Json<Value>)> {
    let rows = sqlx::query(
        "SELECT * FROM card_comments WHERE card_id = ? \
         ORDER BY created_at ASC, rowid ASC",
    )
    .bind(card_id)
    .fetch_all(pool)
    .await
    .map_err(internal_error)?;
    Ok(rows.iter().map(card_comment_from_row).collect())
}

async fn unsent_comments(
    pool: &SqlitePool,
    card_id: &str,
) -> Result<Vec<CardComment>, (StatusCode, Json<Value>)> {
    // The first-run workflow setup prompt is a human-facing board prompt,
    // never an instruction for the ticket agent, so it must not be folded
    // into the dispatch/follow-up prompt as an unsent board-team comment.
    let rows = sqlx::query(
        "SELECT * FROM card_comments WHERE card_id = ? AND sent_to_agent = 0 \
         AND NOT (author_id IS NULL AND author_name = 'Coordinator' \
         AND body LIKE 'This project''s ticket workflow%') \
         ORDER BY created_at ASC, rowid ASC",
    )
    .bind(card_id)
    .fetch_all(pool)
    .await
    .map_err(internal_error)?;
    Ok(rows.iter().map(card_comment_from_row).collect())
}

async fn mark_comments_sent(
    pool: &SqlitePool,
    ids: &[String],
) -> Result<(), (StatusCode, Json<Value>)> {
    if ids.is_empty() {
        return Ok(());
    }
    let now = Utc::now().to_rfc3339();
    for id in ids {
        sqlx::query("UPDATE card_comments SET sent_to_agent = 1, sent_at = ? WHERE id = ?")
            .bind(&now)
            .bind(id)
            .execute(pool)
            .await
            .map_err(internal_error)?;
    }
    Ok(())
}

fn comments_prompt_section(comments: &[CardComment]) -> String {
    if comments.is_empty() {
        return String::new();
    }
    let mut section = String::from("\n\nComments from the board team:");
    for comment in comments {
        section.push_str(&format!("\n- {}: {}", comment.author_name, comment.body));
    }
    section.push('\n');
    section
}

/// Maximum stored size of one card attachment (10 MiB of image bytes).
const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// Request-body ceiling for uploads (base64 expands 10 MiB to ~13.4 MiB).
const ATTACHMENT_BODY_LIMIT_BYTES: usize = 16 * 1024 * 1024;

/// Image content types attachments may carry.
const ATTACHMENT_CONTENT_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// Reduce an uploaded filename to a safe basename: strip any directory
/// components, drop control characters, and cap the length. `None` when
/// nothing usable remains.
fn sanitize_attachment_filename(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(255).collect())
    }
}

/// Identify an image by its magic bytes (the declared content type alone is
/// not trusted). Returns the sniffed content type, if recognised.
fn sniff_image_content_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Minimal strict-ish base64 decoder (std-alphabet, `=` padding; missing
/// padding is tolerated, whitespace is ignored), so uploads need no extra
/// dependency. Invalid input is an `Err(())`.
#[allow(clippy::manual_is_multiple_of)]
fn decode_base64(input: &str) -> Result<Vec<u8>, ()> {
    let cleaned: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if cleaned.is_empty() {
        return Err(());
    }
    let padding = cleaned.bytes().rev().take_while(|&b| b == b'=').count();
    if padding > 2 {
        return Err(());
    }
    let core = &cleaned[..cleaned.len() - padding];
    if core.contains('=') || core.len() % 4 == 1 {
        return Err(());
    }
    if padding > 0 && cleaned.len() % 4 != 0 {
        return Err(());
    }
    let value_of = |c: char| -> Result<u32, ()> {
        match c {
            'A'..='Z' => Ok(c as u32 - 'A' as u32),
            'a'..='z' => Ok(c as u32 - 'a' as u32 + 26),
            '0'..='9' => Ok(c as u32 - '0' as u32 + 52),
            '+' => Ok(62),
            '/' => Ok(63),
            _ => Err(()),
        }
    };
    let values: Vec<u32> = core.chars().map(value_of).collect::<Result<_, _>>()?;
    let mut out = Vec::with_capacity(values.len() * 3 / 4 + 3);
    for chunk in values.chunks(4) {
        let mut v = [0u32; 4];
        v[..chunk.len()].copy_from_slice(chunk);
        out.push(((v[0] << 2) | (v[1] >> 4)) as u8);
        if chunk.len() > 2 {
            out.push((((v[1] & 0x0f) << 4) | (v[2] >> 2)) as u8);
        }
        if chunk.len() > 3 {
            out.push((((v[2] & 0x03) << 6) | v[3]) as u8);
        }
    }
    Ok(out)
}

/// Attachment metadata (never carries the stored bytes).
#[derive(Clone)]
struct CardAttachment {
    id: String,
    card_id: String,
    filename: String,
    content_type: String,
    size_bytes: i64,
    uploaded_by: Option<String>,
    uploader_name: String,
    sent_to_agent: bool,
    sent_at: Option<String>,
    created_at: String,
}

impl CardAttachment {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "card_id": self.card_id,
            "filename": self.filename,
            "content_type": self.content_type,
            "size_bytes": self.size_bytes,
            "uploaded_by": self.uploaded_by,
            "uploader_name": self.uploader_name,
            "sent_to_agent": self.sent_to_agent,
            "sent_at": self.sent_at,
            "created_at": self.created_at,
            "url": format!("/api/cards/{}/attachments/{}", self.card_id, self.id),
        })
    }
}

fn card_attachment_from_row(row: &sqlx::sqlite::SqliteRow) -> CardAttachment {
    CardAttachment {
        id: row.get("id"),
        card_id: row.get("card_id"),
        filename: row.get("filename"),
        content_type: row.get("content_type"),
        size_bytes: row.get("size_bytes"),
        uploaded_by: row.get("uploaded_by"),
        uploader_name: row.get("uploader_name"),
        sent_to_agent: row.get::<i64, _>("sent_to_agent") != 0,
        sent_at: row.get("sent_at"),
        created_at: row.get("created_at"),
    }
}

const ATTACHMENT_METADATA_COLUMNS: &str =
    "id, card_id, filename, content_type, size_bytes, uploaded_by, uploader_name, \
     sent_to_agent, sent_at, created_at";

async fn list_card_attachments_in_db(
    pool: &SqlitePool,
    card_id: &str,
) -> Result<Vec<CardAttachment>, (StatusCode, Json<Value>)> {
    let sql = format!(
        "SELECT {ATTACHMENT_METADATA_COLUMNS} FROM card_attachments \
         WHERE card_id = ? ORDER BY created_at ASC, rowid ASC"
    );
    let rows = sqlx::query(&sql)
        .bind(card_id)
        .fetch_all(pool)
        .await
        .map_err(internal_error)?;
    Ok(rows.iter().map(card_attachment_from_row).collect())
}

/// Attachments a board user uploaded that no agent prompt has carried yet.
async fn unsent_attachments(
    pool: &SqlitePool,
    card_id: &str,
) -> Result<Vec<CardAttachment>, (StatusCode, Json<Value>)> {
    let sql = format!(
        "SELECT {ATTACHMENT_METADATA_COLUMNS} FROM card_attachments \
         WHERE card_id = ? AND sent_to_agent = 0 ORDER BY created_at ASC, rowid ASC"
    );
    let rows = sqlx::query(&sql)
        .bind(card_id)
        .fetch_all(pool)
        .await
        .map_err(internal_error)?;
    Ok(rows.iter().map(card_attachment_from_row).collect())
}

async fn mark_attachments_sent(
    pool: &SqlitePool,
    ids: &[String],
) -> Result<(), (StatusCode, Json<Value>)> {
    if ids.is_empty() {
        return Ok(());
    }
    let now = Utc::now().to_rfc3339();
    for id in ids {
        sqlx::query(
            "UPDATE card_attachments SET sent_to_agent = 1, sent_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(id)
        .execute(pool)
        .await
        .map_err(internal_error)?;
    }
    Ok(())
}

/// Prompt section listing user attachments the agent has not been told
/// about yet, with the `board download` command to fetch each into its
/// worktree. Returns the section plus the attachment ids it mentions
/// (callers mark those sent only after the prompt actually goes out).
fn attachments_prompt_section(
    state: &AppState,
    token: &str,
    card_id: &str,
    attachments: &[CardAttachment],
) -> String {
    if attachments.is_empty() {
        return String::new();
    }
    let prefix = board_cli_prefix(state, token);
    let mut section = String::from("\n\nAttachments from the board team (images):");
    for attachment in attachments {
        section.push_str(&format!(
            "\n- {} ({}, {} bytes) — attachment {}. Download it into your \
             worktree with `{prefix} board download {card_id} {} ./{}` and \
             then read/view the saved file.",
            attachment.filename,
            attachment.content_type,
            attachment.size_bytes,
            attachment.id,
            attachment.id,
            attachment.filename,
        ));
    }
    section.push('\n');
    section
}

/// `(section, mentioned attachment ids)` for a card's unsent attachments.
async fn pending_attachments_prompt(
    state: &AppState,
    token: &str,
    card_id: &str,
) -> Result<(String, Vec<String>), (StatusCode, Json<Value>)> {
    let pending = unsent_attachments(&state.pool, card_id).await?;
    let ids: Vec<String> = pending.iter().map(|a| a.id.clone()).collect();
    Ok((
        attachments_prompt_section(state, token, card_id, &pending),
        ids,
    ))
}

/// Post a system "outcome" comment authored by the Coordinator. Best-effort:
/// failures are logged and ignored so a comment can never fail the transition
/// that triggered it. `sent_to_agent` is 1 so unsent-comment prompt inclusion
/// (dispatch / request-changes) excludes these.
async fn post_outcome_comment(pool: &SqlitePool, card_id: &str, body: &str) {
    post_outcome_comment_with_sent(pool, card_id, body, true).await;
}

/// Post a landing-job outcome comment (landed / failed / needs-input /
/// landing-choice). Unlike coordinator outcome comments these are NOT
/// marked `sent_to_agent`: they are human-facing landing prompts and
/// results, not agent prompts. Marking them sent wakes/labels them as
/// delivered to the card session, which then promises a manual
/// hand-landing that Approve (which starts this board landing job,
/// never the agent) cannot trigger. A human may still use
/// "Send to agent" deliberately; that remains a human-directed action.
async fn post_landing_outcome_comment(pool: &SqlitePool, card_id: &str, body: &str) {
    post_outcome_comment_with_sent(pool, card_id, body, false).await;
}

/// Post a human-facing first-run workflow setup prompt on a Ready card.
/// Kept out of dispatch comments (see `unsent_comments`) and never waking
/// the ticket agent.
async fn post_workflow_outcome_comment(pool: &SqlitePool, card_id: &str, body: &str) {
    post_outcome_comment_with_sent(pool, card_id, body, false).await;
}

/// Surface the first-run workflow setup prompt once per project when the
/// first ticket goes Ready (before dispatch/agent start). The prompt is
/// posted on that Ready card and the project is marked prompted so later
/// tickets never re-prompt; dispatch still proceeds with defaults so the
/// first ticket is never blocked indefinitely (the user can configure
/// settings or explicitly choose "Use defaults" at any time).
async fn maybe_surface_workflow_setup_prompt(
    state: &AppState,
    project_id: &str,
    card_id: &str,
) -> bool {
    let Ok(Some(main_dir)) = state.project_directory(project_id).await else {
        return false;
    };
    // Worktree/branch/commit/landing workflow only applies to git projects;
    // non-git projects dispatch in place with a warning and have no landing.
    if !is_git_dir(&main_dir) {
        return false;
    }
    let Ok(Some(settings)) = fetch_project_settings(&state.pool, project_id).await else {
        return false;
    };
    let info = workflow_setup_info_json(Some(&main_dir), &settings);
    if !info["prompt_required"].as_bool().unwrap_or(false) {
        return false;
    }
    let body = workflow_setup_prompt_body(project_id, Some(&main_dir), &settings);
    post_workflow_outcome_comment(&state.pool, card_id, &body).await;
    let mut updated = settings;
    updated.workflow_prompted = true;
    if let Err(err) = save_project_settings(&state.pool, project_id, &updated).await {
        tracing::error!(
            "failed to persist workflow setup prompt state for project {project_id}: {err}"
        );
    }
    publish_board_changed(state, project_id, Some(card_id));
    true
}

fn review_setup_prompt_body(project_id: &str, settings: &ProjectSettings) -> String {
    format!(
        "This project's review policy isn't configured yet — this first finished \
         ticket has reached Review under the default human review gate: a human \
         reviews the work and approves (or requests changes) before it can land.\n\n\
         Current review defaults: mode={mode}; request-changes behavior={request_changes}; \
         auto-approve={auto_approve}; human final gate={human_final_gate}.\n\n\
         You can keep human review, or opt into AI review / hybrid review instead:\n\
         - Configure AI/hybrid review in Project settings in the board UI (or the \
         coordinator via the update_project_settings action): choose the reviewer \
         agent (reviewer_agent_slug) and reviewer model (reviewer_model), the \
         request-changes behavior (human stays in the loop, or the reviewer sends \
         changes back to the agent / comments only), whether the reviewer may \
         auto-approve, and whether a human final gate still remains before landing: \
         PUT /api/projects/{project_id}/settings with \
         {{\"review\":{{\"mode\":\"ai|hybrid\",\"reviewer_agent_slug\":\"<slug>\",\
         \"reviewer_model\":\"<provider/model>\",\"request_changes\":\"human|agent|comment\",\
         \"auto_approve\":false,\"human_final_gate\":true}}}};\n\
         - Or explicitly keep the default: Use defaults (human review) / \
         POST /api/projects/{project_id}/workflow-setup with {{\"use_defaults\":true}} \
         (this records the human-review acknowledgement).\n\
         This prompt is human-facing (it is not sent to the ticket agent), is \
         shown once per project at the first Review handoff, and never re-prompts \
         once acknowledged or configured. Review settings remain editable later \
         from Project settings.",
        mode = settings.review.mode,
        request_changes = settings.review.on_request_changes,
        auto_approve = settings.review.auto_approve,
        human_final_gate = !settings.review.auto_starts_landing(),
    )
}

/// Surface the one-time first-review review-policy prompt once per project
/// when the first card reaches Review (finished-session handoff or a manual
/// move). Human-facing only (never sent to the agent); skipped when a review
/// policy is already configured or the human-review default was already
/// acknowledged. The card still waits in Review as usual — nothing is
/// auto-approved by showing this prompt.
async fn maybe_surface_review_setup_prompt(
    state: &AppState,
    project_id: &str,
    card_id: &str,
) -> bool {
    let Ok(Some(settings)) = fetch_project_settings(&state.pool, project_id).await else {
        return false;
    };
    let info = review_setup_info_json(&settings);
    if !info["prompt_required"].as_bool().unwrap_or(false) {
        return false;
    }
    let body = review_setup_prompt_body(project_id, &settings);
    post_workflow_outcome_comment(&state.pool, card_id, &body).await;
    let mut updated = settings;
    updated.review_prompted = true;
    if let Err(err) = save_project_settings(&state.pool, project_id, &updated).await {
        tracing::error!(
            "failed to persist review setup prompt state for project {project_id}: {err}"
        );
    }
    publish_board_changed(state, project_id, Some(card_id));
    true
}

async fn post_outcome_comment_with_sent(
    pool: &SqlitePool,
    card_id: &str,
    body: &str,
    sent_to_agent: bool,
) {
    let now = Utc::now().to_rfc3339();
    let id = uuid::Uuid::new_v4().to_string();
    let sent_at: Option<String> = if sent_to_agent { Some(now.clone()) } else { None };
    if let Err(err) = sqlx::query(
        "INSERT INTO card_comments \
         (id, card_id, author_id, author_name, body, sent_to_agent, sent_at, created_at) \
         VALUES (?, ?, NULL, 'Coordinator', ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(card_id)
    .bind(body)
    .bind(i64::from(sent_to_agent))
    .bind(&sent_at)
    .bind(&now)
    .execute(pool)
    .await
    {
        tracing::error!("failed to post outcome comment for card {card_id}: {err}");
    }
}

/// Has this exact needs-input body already been posted for the card
/// in the current landing generation? A landing-choice cancel starts
/// a new generation, so an identical body posted before the latest
/// cancel does not suppress a fresh needs-input comment.
async fn needs_input_already_posted(pool: &SqlitePool, card_id: &str, body: &str) -> bool {
    let rows = match sqlx::query_scalar::<_, String>(
        "SELECT body FROM card_comments WHERE card_id = ? ORDER BY rowid ASC",
    )
    .bind(card_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::error!("landing: failed to check needs-input dedup for {card_id}: {err}");
            return false;
        }
    };
    let mut last_identical: Option<usize> = None;
    let mut last_cancel: Option<usize> = None;
    for (idx, existing) in rows.iter().enumerate() {
        if existing == body {
            last_identical = Some(idx);
        }
        if existing.starts_with("Landing cancelled by user choice") {
            last_cancel = Some(idx);
        }
    }
    match (last_identical, last_cancel) {
        (Some(identical), Some(cancel)) => identical > cancel,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Human-readable agent label for outcome comments: a custom agent renders
/// as `{slug} ({provider_id}/{model_id}[#{variant}])`, anything else as
/// `{agent_slug or 'build'} (default model)`.
async fn agent_label(
    pool: &SqlitePool,
    agent_id: Option<&str>,
    agent_slug: Option<&str>,
) -> String {
    if let Some(agent_id) = agent_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(Some(agent_row)) = fetch_agent_row(pool, agent_id).await {
            let slug: String = agent_row.get("slug");
            let slug = slug.trim();
            let provider_id: Option<String> = agent_row.get("provider_id");
            let model_id: Option<String> = agent_row.get("model_id");
            let variant: Option<String> = agent_row.get("variant");
            if !slug.is_empty() {
                if let (Some(provider_id), Some(model_id)) = (provider_id, model_id) {
                    if !provider_id.trim().is_empty() && !model_id.trim().is_empty() {
                        let mut label = format!("{slug} ({provider_id}/{model_id}");
                        if let Some(variant) = variant.filter(|v| !v.trim().is_empty()) {
                            label.push('#');
                            label.push_str(&variant);
                        }
                        label.push(')');
                        return label;
                    }
                }
                return format!("{slug} (default model)");
            }
        }
    }
    let slug = agent_slug
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("build");
    format!("{slug} (default model)")
}

/// Like [`agent_label`], but a model picked for the ticket itself wins
/// over the agent's own model in the label (it is the model that
/// actually ran). Falls back to [`agent_label`] when the card picks no
/// model or cannot be read.
async fn agent_label_for_card(
    pool: &SqlitePool,
    card_id: &str,
    agent_id: Option<&str>,
    agent_slug: Option<&str>,
) -> String {
    if let Ok(Some(row)) = sqlx::query(
        "SELECT model_provider_id, model_id, model_variant FROM cards WHERE id = ?",
    )
    .bind(card_id)
    .fetch_optional(pool)
    .await
    {
        let ticket_model = card_model_from_row(&row);
        if ticket_model.is_set() {
            let slug = match agent_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(id) => match fetch_agent_row(pool, id).await {
                    Ok(Some(agent_row)) => agent_row
                        .get::<String, _>("slug")
                        .trim()
                        .to_owned(),
                    _ => String::new(),
                },
                None => String::new(),
            };
            let slug = if !slug.is_empty() {
                slug
            } else {
                agent_slug
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("build")
                    .to_owned()
            };
            let mut label = format!(
                "{slug} ({}/{})",
                ticket_model.provider_id.as_deref().unwrap_or_default(),
                ticket_model.model_id.as_deref().unwrap_or_default()
            );
            if let Some(variant) = ticket_model.variant.as_deref() {
                label.push('#');
                label.push_str(variant);
            }
            label.push(')');
            return label;
        }
    }
    agent_label(pool, agent_id, agent_slug).await
}

fn agent_json(row: &sqlx::sqlite::SqliteRow) -> Value {
    let tags_text: String = row.get::<String, _>("tags");
    let tags: Value = serde_json::from_str(&tags_text).unwrap_or_else(|_| json!([]));
    // A row whose defining .opencode/agents/<slug>.md file has been
    // deleted is orphaned (kept so pinned cards keep resolving, and a
    // restored file re-syncs onto the same id). Rows materialised from
    // OpenCode global/builtin agents have no project file (file_path
    // NULL) and are not orphaned.
    let orphaned = match row.try_get::<Option<String>, _>("file_path") {
        Ok(Some(path)) => !Path::new(&path).exists(),
        _ => false,
    };
    json!({
        "id": row.get::<String, _>("id"),
        "project_id": row.get::<String, _>("project_id"),
        "slug": row.get::<String, _>("slug"),
        "name": row.get::<String, _>("name"),
        "description": row.get::<String, _>("description"),
        "mode": row.get::<String, _>("mode"),
        "provider_id": row.get::<Option<String>, _>("provider_id"),
        "model_id": row.get::<Option<String>, _>("model_id"),
        "variant": row.get::<Option<String>, _>("variant"),
        "system": row.get::<String, _>("system"),
        "color": row.get::<Option<String>, _>("color"),
        "steps": row.get::<Option<i64>, _>("steps"),
        "tags": tags,
        "max_concurrent": row.get::<i64, _>("max_concurrent"),
        "enabled": row.get::<i64, _>("enabled") != 0,
        "orphaned": orphaned,
        "file_path": row.get::<Option<String>, _>("file_path"),
        "created_at": row.get::<String, _>("created_at"),
        "updated_at": row.get::<String, _>("updated_at"),
    })
}

async fn fetch_agent_row(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<sqlx::sqlite::SqliteRow>, sqlx::Error> {
    sqlx::query("SELECT * FROM agents WHERE id = ?")
        .bind(agent_id)
        .fetch_optional(pool)
        .await
}

fn valid_slug(slug: &str) -> bool {
    let mut chars = slug.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

async fn allocate_ticket_key(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<(i64, String), sqlx::Error> {
    let name: Option<String> =
        sqlx::query_scalar("SELECT name FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    let name = name.ok_or(sqlx::Error::RowNotFound)?;
    sqlx::query("UPDATE projects SET next_ticket_seq = next_ticket_seq + 1 WHERE id = ?")
        .bind(project_id)
        .execute(pool)
        .await?;
    let seq: i64 = sqlx::query_scalar("SELECT next_ticket_seq FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_one(pool)
        .await?;
    Ok((seq, format!("{}-{}", derive_prefix(&name), seq)))
}

async fn resolve_card_id(
    pool: &SqlitePool,
    id_or_key: &str,
) -> Result<Option<String>, sqlx::Error> {
    let exact: Option<String> = sqlx::query_scalar("SELECT id FROM cards WHERE id = ?")
        .bind(id_or_key)
        .fetch_optional(pool)
        .await?;
    if exact.is_some() {
        return Ok(exact);
    }
    sqlx::query_scalar(
        "SELECT id FROM cards WHERE upper(ticket_key) = upper(?)",
    )
    .bind(id_or_key)
    .fetch_optional(pool)
    .await
}

async fn fetch_card_row(
    pool: &SqlitePool,
    card_id: &str,
) -> Result<Option<sqlx::sqlite::SqliteRow>, sqlx::Error> {
    let Some(resolved_id) = resolve_card_id(pool, card_id).await? else {
        return Ok(None);
    };
    sqlx::query("SELECT * FROM cards WHERE id = ?")
        .bind(resolved_id)
        .fetch_optional(pool)
        .await
}

async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn setup_status(State(state): State<AppState>) -> Result<Json<Value>, StatusCode> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&state.pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({ "needs_setup": count == 0 })))
}

async fn bootstrap(
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    let email = payload
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let password = payload
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    if email.is_empty() || name.is_empty() {
        return Err(bad_request("email and name are required"));
    }
    if password.len() < 8 {
        return Err(bad_request("password must be at least 8 characters"));
    }

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&state.pool)
        .await
        .map_err(internal_error)?;
    if count > 0 {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({ "error": "setup already completed" })),
        ));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let password_hash = hash_password(&password).map_err(internal_error)?;
    let now = Utc::now().to_rfc3339();

    sqlx::query(
        "INSERT INTO users (id, email, name, password_hash, is_admin, created_at) \
         VALUES (?, ?, ?, ?, 1, ?)",
    )
    .bind(&id)
    .bind(&email)
    .bind(&name)
    .bind(&password_hash)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;

    let token = create_session(&state.pool, &id)
        .await
        .map_err(internal_error)?;

    Ok((
        StatusCode::CREATED,
        [(header::SET_COOKIE, session_cookie(&state, &token))],
        Json(user_json(&id, &email, &name, true)),
    ))
}

async fn login(
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> Result<impl IntoResponse, Unauthorized> {
    let email = payload
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let password = payload
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let row =
        sqlx::query("SELECT id, email, name, password_hash, is_admin FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| unauthorized())?;

    let Some(row) = row else {
        return Err(unauthorized());
    };

    let stored_hash: String = row.get("password_hash");
    if !password_matches(password, &stored_hash) {
        return Err(unauthorized());
    }

    let id: String = row.get("id");
    let user_email: String = row.get("email");
    let name: String = row.get("name");
    let is_admin = row.get::<i64, _>("is_admin") != 0;

    let token = create_session(&state.pool, &id)
        .await
        .map_err(|_| unauthorized())?;

    Ok((
        StatusCode::OK,
        [(header::SET_COOKIE, session_cookie(&state, &token))],
        Json(user_json(&id, &user_email, &name, is_admin)),
    ))
}

async fn me(user: AuthUser) -> Json<Value> {
    Json(user_json(&user.id, &user.email, &user.name, user.is_admin))
}

async fn logout(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
        .bind(&user.token_hash)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;

    Ok((
        StatusCode::OK,
        [(header::SET_COOKIE, clear_session_cookie(&state))],
        Json(json!({ "status": "ok" })),
    ))
}

async fn list_users(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<Vec<Value>>, (StatusCode, Json<Value>)> {
    if !user.is_admin {
        return Err(forbidden());
    }
    let rows = sqlx::query(
        "SELECT id, email, name, is_admin, created_at FROM users ORDER BY created_at ASC, rowid ASC",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(Json(rows.iter().map(user_json_with_created_at).collect()))
}

async fn create_user(
    State(state): State<AppState>,
    user: AuthUser,
    Json(payload): Json<Value>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    if !user.is_admin {
        return Err(forbidden());
    }
    let email = payload
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let password = payload
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let is_admin = payload
        .get("is_admin")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if email.is_empty() || name.is_empty() {
        return Err(bad_request("email and name are required"));
    }
    if password.len() < 8 {
        return Err(bad_request("password must be at least 8 characters"));
    }

    let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE email = ?")
        .bind(&email)
        .fetch_one(&state.pool)
        .await
        .map_err(internal_error)?;
    if existing > 0 {
        return Err(conflict("email already exists"));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let password_hash = hash_password(&password).map_err(internal_error)?;
    let now = Utc::now().to_rfc3339();

    let result = sqlx::query(
        "INSERT INTO users (id, email, name, password_hash, is_admin, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&email)
    .bind(&name)
    .bind(&password_hash)
    .bind(if is_admin { 1_i64 } else { 0_i64 })
    .bind(&now)
    .execute(&state.pool)
    .await;
    if let Err(err) = result {
        if err.to_string().contains("UNIQUE") {
            return Err(conflict("email already exists"));
        }
        return Err(internal_error(err));
    }

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "email": email,
            "name": name,
            "is_admin": is_admin,
            "created_at": now,
        })),
    ))
}

async fn list_projects(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<Vec<Value>>, (StatusCode, Json<Value>)> {
    // A Bearer token only ever sees its own project (this is also how the
    // `board` CLI discovers its scoped project from BOARD_TOKEN alone).
    let rows = if let Some(scope) = &user.api_token {
        sqlx::query(
            "SELECT id, name, directory, opencode_project_id, settings_json, created_at, updated_at \
             FROM projects WHERE id = ? ORDER BY created_at ASC, rowid ASC",
        )
        .bind(&scope.project_id)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?
    } else {
        sqlx::query(
            "SELECT id, name, directory, opencode_project_id, settings_json, created_at, updated_at \
             FROM projects ORDER BY created_at ASC, rowid ASC",
        )
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?
    };
    Ok(Json(rows.iter().map(project_json).collect()))
}

async fn create_project(
    State(state): State<AppState>,
    _user: AuthUser,
    Json(payload): Json<Value>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if name.is_empty() {
        return Err(bad_request("name is required"));
    }
    let directory_raw = payload
        .get("directory")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if directory_raw.is_empty() {
        return Err(bad_request("directory is required"));
    }

    let canonical_dir = canonicalize_or_normalize(Path::new(&directory_raw));
    let under_root = state
        .project_roots
        .iter()
        .any(|root| canonical_dir.starts_with(canonicalize_or_normalize(root)));
    if !under_root {
        return Err(bad_request("directory is outside project roots"));
    }
    let directory = canonical_dir.display().to_string();

    let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE directory = ?")
        .bind(&directory)
        .fetch_one(&state.pool)
        .await
        .map_err(internal_error)?;
    if existing > 0 {
        return Err(conflict("directory already exists"));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();

    let result = sqlx::query(
        "INSERT INTO projects (id, name, directory, opencode_project_id, created_at, updated_at) \
         VALUES (?, ?, ?, NULL, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&directory)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    if let Err(err) = result {
        if err.to_string().contains("UNIQUE") {
            return Err(conflict("directory already exists"));
        }
        return Err(internal_error(err));
    }

    seed_project_lists(&state.pool, &id, &now).await?;

    publish_board_changed(&state, &id, None);

    let is_git = is_git_dir(&directory);
    let settings = ProjectSettings::default();
    let settings_json = settings.to_api_json();
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "prefix": derive_prefix(&name),
            "name": name,
            "directory": directory,
            "is_git": is_git,
            "settings": settings_json.clone(),
            "ticket_start": settings_json.get("ticket_start").cloned().unwrap_or(Value::Null),
            "landing_settings": settings_json.get("landing").cloned().unwrap_or(Value::Null),
            "review_settings": settings_json.get("review").cloned().unwrap_or(Value::Null),
            "created_at": now,
        })),
    ))
}

async fn project_directory_for_settings(
    state: &AppState,
    project_id: &str,
) -> Result<String, (StatusCode, Json<Value>)> {
    let directory: Option<String> =
        sqlx::query_scalar("SELECT directory FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal_error)?;
    directory.ok_or_else(not_found)
}

async fn get_project_settings(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if user.is_api_token() {
        return Err(forbidden());
    }
    user.require_project_scope(&project_id)?;
    let main_dir = project_directory_for_settings(&state, &project_id).await?;
    let Some(settings) = fetch_project_settings(&state.pool, &project_id)
        .await
        .map_err(internal_error)?
    else {
        return Err(not_found());
    };
    Ok(Json(project_settings_api_json(
        Some(&project_id),
        Some(&main_dir),
        &settings,
    )))
}

async fn put_project_settings(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if user.is_api_token() {
        return Err(forbidden());
    }
    user.require_project_scope(&project_id)?;
    let main_dir = project_directory_for_settings(&state, &project_id).await?;
    let Some(existing) = fetch_project_settings(&state.pool, &project_id)
        .await
        .map_err(internal_error)?
    else {
        return Err(not_found());
    };
    let mut updated = apply_project_settings_patch(&existing, &payload)
        .map_err(|err| bad_request(&err))?;
    validate_project_default_agent(&state, &project_id, &updated.ticket_start.default_agent)
        .await
        .map_err(|err| bad_request(&err))?;
    updated.acknowledged = true;
    updated.workflow_acknowledged = true;
    updated.workflow_prompted = true;
    if payload_mentions_review_settings(&payload) {
        updated.review_acknowledged = true;
        updated.review_prompted = true;
    }
    save_project_settings(&state.pool, &project_id, &updated)
        .await
        .map_err(internal_error)?;
    publish_board_changed(&state, &project_id, None);
    Ok(Json(project_settings_api_json(
        Some(&project_id),
        Some(&main_dir),
        &updated,
    )))
}

async fn patch_project_settings(
    state: State<AppState>,
    user: AuthUser,
    project_id: AxumPath<String>,
    payload: Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    put_project_settings(state, user, project_id, payload).await
}

async fn post_project_landing_setup(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if user.is_api_token() {
        return Err(forbidden());
    }
    user.require_project_scope(&project_id)?;
    let main_dir = project_directory_for_settings(&state, &project_id).await?;
    let Some(obj) = payload.as_object() else {
        return Err(bad_request("landing setup payload must be a JSON object"));
    };
    let use_defaults = obj
        .get("use_defaults")
        .and_then(setting_bool)
        .unwrap_or(false);
    let has_settings_fields = obj.keys().any(|key| key != "use_defaults");
    if !use_defaults && !has_settings_fields {
        return Err(bad_request(
            "use_defaults:true or landing settings fields are required",
        ));
    }
    let Some(existing) = fetch_project_settings(&state.pool, &project_id)
        .await
        .map_err(internal_error)?
    else {
        return Err(not_found());
    };
    let mut updated = if has_settings_fields {
        apply_project_settings_patch(&existing, &payload).map_err(|err| bad_request(&err))?
    } else {
        existing
    };
    validate_project_default_agent(&state, &project_id, &updated.ticket_start.default_agent)
        .await
        .map_err(|err| bad_request(&err))?;
    updated.acknowledged = true;
    updated.workflow_acknowledged = true;
    updated.workflow_prompted = true;
    if payload_mentions_review_settings(&payload) {
        updated.review_acknowledged = true;
        updated.review_prompted = true;
    }
    save_project_settings(&state.pool, &project_id, &updated)
        .await
        .map_err(internal_error)?;
    publish_board_changed(&state, &project_id, None);
    Ok(Json(project_settings_api_json(
        Some(&project_id),
        Some(&main_dir),
        &updated,
    )))
}

/// First-run workflow setup answer surface: accepts `{"use_defaults":true}`
/// or ticket_start/landing settings fields. Persists the answer once per
/// project; saving settings or choosing defaults clears the workflow prompt
/// and acknowledges both start and landing defaults.
async fn post_project_workflow_setup(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if user.is_api_token() {
        return Err(forbidden());
    }
    user.require_project_scope(&project_id)?;
    let main_dir = project_directory_for_settings(&state, &project_id).await?;
    let Some(obj) = payload.as_object() else {
        return Err(bad_request("workflow setup payload must be a JSON object"));
    };
    let use_defaults = obj
        .get("use_defaults")
        .and_then(setting_bool)
        .unwrap_or(false);
    let has_settings_fields = obj.keys().any(|key| {
        !matches!(
            key.as_str(),
            "use_defaults" | "workflow_prompted" | "workflow_acknowledged" | "acknowledged"
        )
    });
    if !use_defaults && !has_settings_fields && obj.get("acknowledged").is_none() {
        return Err(bad_request(
            "use_defaults:true or workflow settings fields are required",
        ));
    }
    let Some(existing) = fetch_project_settings(&state.pool, &project_id)
        .await
        .map_err(internal_error)?
    else {
        return Err(not_found());
    };
    let mut updated = if has_settings_fields {
        apply_project_settings_patch(&existing, &payload).map_err(|err| bad_request(&err))?
    } else {
        existing
    };
    validate_project_default_agent(&state, &project_id, &updated.ticket_start.default_agent)
        .await
        .map_err(|err| bad_request(&err))?;
    updated.acknowledged = true;
    updated.workflow_acknowledged = true;
    updated.workflow_prompted = true;
    if use_defaults || payload_mentions_review_settings(&payload) {
        // Choosing defaults records human review as the acknowledged default;
        // explicitly saving a review policy acknowledges it likewise.
        updated.review_acknowledged = true;
        updated.review_prompted = true;
    }
    save_project_settings(&state.pool, &project_id, &updated)
        .await
        .map_err(internal_error)?;
    publish_board_changed(&state, &project_id, None);
    Ok(Json(project_settings_api_json(
        Some(&project_id),
        Some(&main_dir),
        &updated,
    )))
}

/// Canonical board column kinds, in display order. The All-projects board
/// groups cards from every project by these kinds.
const CANONICAL_LIST_KINDS: [(&str, &str); 6] = [
    ("backlog", "Backlog"),
    ("ready", "Ready"),
    ("in_progress", "In Progress"),
    ("review", "Review"),
    ("done", "Done"),
    ("blocked", "Blocked"),
];

/// Optional server-side board filters (the UI primarily filters client-side;
/// these mirror the same search/label/agent semantics for API callers).
/// All fields are optional: no query string means an unfiltered board.
/// - `q` / `search` / `query`: case-insensitive terms matched against the
///   card title, description and labels (every term must match).
/// - `label` / `labels`: comma-separated label(s); every label must be
///   present on the card (case-insensitive exact match).
/// - `agent_id` / `agent` / `assigned_agent`: assigned (`agent_id`) or
///   pinned (`pinned_agent_id`) agent id, or agent slug; the sentinel
///   `__unassigned__` / `unassigned` matches cards with no agent.
#[derive(Debug, Default, Deserialize)]
struct BoardFilterParams {
    q: Option<String>,
    search: Option<String>,
    query: Option<String>,
    label: Option<String>,
    labels: Option<String>,
    agent_id: Option<String>,
    agent: Option<String>,
    assigned_agent: Option<String>,
}

impl BoardFilterParams {
    fn text_query(&self) -> String {
        for value in [&self.q, &self.search, &self.query] {
            if let Some(raw) = (*value).as_deref() {
                let text = raw.trim();
                if !text.is_empty() {
                    return text.to_owned();
                }
            }
        }
        String::new()
    }

    fn requested_labels(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for raw in [&self.label, &self.labels].into_iter().flatten() {
            for part in raw.split(',') {
                let label = part.trim().to_ascii_lowercase();
                if !label.is_empty() && !out.contains(&label) {
                    out.push(label);
                }
            }
        }
        out
    }

    fn requested_agent(&self) -> Option<String> {
        for value in [&self.agent_id, &self.assigned_agent, &self.agent] {
            if let Some(raw) = (*value).as_deref() {
                let text = raw.trim();
                if !text.is_empty() {
                    return Some(text.to_owned());
                }
            }
        }
        None
    }

    fn is_unfiltered(&self) -> bool {
        self.text_query().is_empty()
            && self.requested_labels().is_empty()
            && self.requested_agent().is_none()
    }
}

/// Whether a `card_json` value matches the board filters. The text query is
/// matched (term by term, case-insensitively) against title, description and
/// labels; label filters require every requested label; the agent filter
/// accepts the assigned or pinned agent id/slug.
fn card_matches_board_filters(card: &Value, params: &BoardFilterParams) -> bool {
    if params.is_unfiltered() {
        return true;
    }
    let text_query = params.text_query();
    if !text_query.is_empty() {
        let labels_text = card
            .get("labels")
            .and_then(Value::as_array)
            .map(|labels| {
                labels
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let haystack = format!(
            "{} {} {}",
            card.get("title")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            card.get("description")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            labels_text
        )
        .to_ascii_lowercase();
        for term in text_query.to_ascii_lowercase().split_whitespace() {
            if !haystack.contains(term) {
                return false;
            }
        }
    }
    let requested_labels = params.requested_labels();
    if !requested_labels.is_empty() {
        let card_labels: Vec<String> = card
            .get("labels")
            .and_then(Value::as_array)
            .map(|labels| {
                labels
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|label| label.trim().to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        for label in &requested_labels {
            if !card_labels.contains(label) {
                return false;
            }
        }
    }
    if let Some(agent) = params.requested_agent() {
        let agent_id = card.get("agent_id").and_then(Value::as_str);
        let pinned_agent_id = card.get("pinned_agent_id").and_then(Value::as_str);
        let agent_slug = card
            .get("agent_slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if agent == "__unassigned__" || agent.eq_ignore_ascii_case("unassigned") {
            if agent_id.is_some() || pinned_agent_id.is_some() || agent_slug.is_some() {
                return false;
            }
        } else {
            let matches = [agent_id, pinned_agent_id].iter().any(|candidate| {
                candidate
                    .map(|candidate| candidate == agent)
                    .unwrap_or(false)
            }) || agent_slug
                .map(|slug| slug.eq_ignore_ascii_case(&agent))
                .unwrap_or(false);
            if !matches {
                return false;
            }
        }
    }
    true
}

/// Build the aggregated "All projects" board: cards from every project
/// grouped into one list per canonical kind. Every card keeps its
/// `project_id` and additionally carries `project_name` (and `list_kind`)
/// so the UI can show the project on each card. The flat `cards` array and
/// the per-project `boards` (real lists) are included alongside the grouped
/// `lists` for API callers that prefer those shapes.
async fn all_projects_board_response(
    state: &AppState,
    params: &BoardFilterParams,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let project_rows = sqlx::query(
        "SELECT id, name, directory, opencode_project_id, settings_json, created_at, updated_at \
         FROM projects ORDER BY created_at ASC, rowid ASC",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let projects: Vec<Value> = project_rows.iter().map(project_json).collect();

    let list_rows = sqlx::query(
        "SELECT id, project_id, name, kind, position, created_at FROM lists \
         ORDER BY project_id ASC, position ASC, created_at ASC, rowid ASC",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;

    let card_rows = sqlx::query(
        "SELECT c.*, l.kind AS list_kind, l.name AS list_name, p.name AS project_name \
         FROM cards c \
         JOIN lists l ON l.id = c.list_id \
         JOIN projects p ON p.id = c.project_id \
         ORDER BY p.created_at ASC, p.rowid ASC, c.position ASC, c.created_at ASC, c.rowid ASC",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;

    let mut flat_cards: Vec<Value> = Vec::new();
    for card_row in &card_rows {
        let mut card = card_json_with_agent(&state.pool, card_row).await?;
        let project_name: Option<String> = card_row.try_get("project_name").ok().flatten();
        let list_kind: Option<String> = card_row.try_get("list_kind").ok().flatten();
        if let Some(obj) = card.as_object_mut() {
            obj.insert(
                "project_name".to_owned(),
                project_name.map(Value::String).unwrap_or(Value::Null),
            );
            obj.insert(
                "list_kind".to_owned(),
                list_kind.clone().map(Value::String).unwrap_or(Value::Null),
            );
            obj.insert(
                "kind".to_owned(),
                list_kind.map(Value::String).unwrap_or(Value::Null),
            );
        }
        if card_matches_board_filters(&card, params) {
            flat_cards.push(card);
        }
    }

    // Grouped-by-kind lists (canonical order first, then any extra kinds in
    // first-seen order from the real lists).
    let mut kind_order: Vec<String> = CANONICAL_LIST_KINDS
        .iter()
        .map(|(kind, _name)| kind.to_string())
        .collect();
    let mut kind_names: std::collections::HashMap<String, String> = CANONICAL_LIST_KINDS
        .iter()
        .map(|(kind, name)| ((*kind).to_owned(), (*name).to_owned()))
        .collect();
    // The first real list seen per kind wins over the canonical default
    // name, so a display rename (kind unchanged) shows in this grouped view.
    let mut seen_kinds: Vec<String> = Vec::new();
    for list_row in &list_rows {
        let kind: String = list_row.get("kind");
        if !kind_order.contains(&kind) {
            kind_order.push(kind.clone());
        }
        if !seen_kinds.contains(&kind) {
            seen_kinds.push(kind.clone());
            kind_names.insert(kind, list_row.get("name"));
        }
    }
    let mut lists = Vec::new();
    for kind in &kind_order {
        let cards: Vec<Value> = flat_cards
            .iter()
            .filter(|card| {
                card.get("list_kind")
                    .and_then(Value::as_str)
                    .map(|card_kind| card_kind == kind.as_str())
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        lists.push(json!({
            "id": format!("all-{kind}"),
            "project_id": Value::Null,
            "name": kind_names.get(kind).cloned().unwrap_or_else(|| kind.clone()),
            "kind": kind,
            "position": kind_order.iter().position(|known| known == kind).unwrap_or(0) as f64,
            "cards": cards,
        }));
    }

    // Per-project boards with their real lists, for callers that want the
    // flattened shape instead of the grouped-by-kind one.
    let mut boards = Vec::new();
    for (index, project_row) in project_rows.iter().enumerate() {
        let project_id: String = project_row.get("id");
        let project_lists: Vec<Value> = list_rows
            .iter()
            .filter(|list_row| list_row.get::<String, _>("project_id") == project_id)
            .map(|list_row| {
                let list_id: String = list_row.get("id");
                let cards: Vec<Value> = flat_cards
                    .iter()
                    .filter(|card| {
                        card.get("list_id").and_then(Value::as_str) == Some(list_id.as_str())
                    })
                    .cloned()
                    .collect();
                json!({
                    "id": list_id,
                    "project_id": project_id,
                    "name": list_row.get::<String, _>("name"),
                    "kind": list_row.get::<String, _>("kind"),
                    "position": list_row.get::<f64, _>("position"),
                    "created_at": list_row.get::<String, _>("created_at"),
                    "cards": cards,
                })
            })
            .collect();
        boards.push(json!({
            "project": projects.get(index).cloned().unwrap_or(Value::Null),
            "lists": project_lists,
        }));
    }

    Ok(json!({
        "project": Value::Null,
        "all_projects": true,
        "is_all_projects": true,
        "view": "all-projects",
        "projects": projects,
        "lists": lists,
        "cards": flat_cards,
        "boards": boards,
    }))
}

async fn get_all_projects_board(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(params): Query<BoardFilterParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(all_projects_board_response(&state, &params).await?))
}

async fn get_board(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Query(params): Query<BoardFilterParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Sentinel ids for the aggregated view, so `/api/projects/all/board`
    // (and `all-projects`) returns every project's cards grouped by kind
    // instead of looking up a project literally named "all".
    if project_id == "all" || project_id == "all-projects" || project_id == "*" {
        return Ok(Json(all_projects_board_response(&state, &params).await?));
    }
    user.require_project_scope(&project_id)?;
    let project_row = sqlx::query(
        "SELECT id, name, directory, opencode_project_id, settings_json, created_at, updated_at \
         FROM projects WHERE id = ?",
    )
    .bind(&project_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let Some(project_row) = project_row else {
        return Err(not_found());
    };
    let project = project_json(&project_row);

    let list_rows = sqlx::query(
        "SELECT id, project_id, name, kind, position, created_at FROM lists \
         WHERE project_id = ? ORDER BY position ASC, created_at ASC, rowid ASC",
    )
    .bind(&project_id)
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;

    let mut lists = Vec::new();
    for list_row in &list_rows {
        let list_id: String = list_row.get("id");
        let card_rows = sqlx::query("SELECT * FROM cards WHERE list_id = ? ORDER BY position ASC, created_at ASC, rowid ASC")
            .bind(&list_id)
            .fetch_all(&state.pool)
            .await
            .map_err(internal_error)?;
        let mut cards = Vec::new();
        for card_row in &card_rows {
            let card = card_json_with_agent(&state.pool, card_row).await?;
            if card_matches_board_filters(&card, &params) {
                cards.push(card);
            }
        }
        lists.push(json!({
            "id": list_id,
            "project_id": list_row.get::<String, _>("project_id"),
            "name": list_row.get::<String, _>("name"),
            "kind": list_row.get::<String, _>("kind"),
            "position": list_row.get::<f64, _>("position"),
            "created_at": list_row.get::<String, _>("created_at"),
            "cards": cards,
        }));
    }

    Ok(Json(json!({ "project": project, "lists": lists })))
}

/// Maximum display-name length for a board column (rename).
const MAX_LIST_NAME_LEN: usize = 80;

/// Rename / display-reorder one board column: `PATCH /api/lists/{id}` with
/// `{ "name": "...", "position": 2.5 }` (either or both). This is
/// display-only: `kind` is never changed (any `kind` in the payload is
/// ignored), so coordinator semantics keyed on kind keep working no matter
/// what a column is called or where it sits. Human (cookie) auth only in
/// practice: Bearer API tokens are not allowlisted for this route.
async fn patch_list(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(list_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = sqlx::query(
        "SELECT id, project_id, name, kind, position, created_at FROM lists WHERE id = ?",
    )
    .bind(&list_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let project_id: String = row.get("project_id");
    user.require_project_scope(&project_id)?;

    let mut name: String = row.get("name");
    let mut position: f64 = row.get("position");
    let mut changed = false;
    if let Some(value) = payload.get("name") {
        let Some(text) = value.as_str() else {
            return Err(bad_request("name must be a string"));
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(bad_request("name must not be empty"));
        }
        if trimmed.chars().count() > MAX_LIST_NAME_LEN {
            return Err(bad_request("name must be at most 80 characters"));
        }
        name = trimmed.to_owned();
        changed = true;
    }
    if let Some(value) = payload.get("position") {
        let Some(number) = value.as_f64().filter(|n| n.is_finite()) else {
            return Err(bad_request("position must be a number"));
        };
        position = number;
        changed = true;
    }
    // `kind` is deliberately not read from the payload: renaming or
    // reordering a column must never change coordinator semantics.
    if !changed {
        return Err(bad_request(
            "nothing to update: provide name and/or position",
        ));
    }

    sqlx::query("UPDATE lists SET name = ?, position = ? WHERE id = ?")
        .bind(&name)
        .bind(position)
        .bind(&list_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;

    publish_board_changed(&state, &project_id, None);

    let updated = sqlx::query(
        "SELECT id, project_id, name, kind, position, created_at FROM lists WHERE id = ?",
    )
    .bind(&list_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let Some(updated) = updated else {
        return Err(not_found());
    };
    Ok(Json(json!({
        "id": updated.get::<String, _>("id"),
        "project_id": updated.get::<String, _>("project_id"),
        "name": updated.get::<String, _>("name"),
        "kind": updated.get::<String, _>("kind"),
        "position": updated.get::<f64, _>("position"),
        "created_at": updated.get::<String, _>("created_at"),
    })))
}

fn payload_string_field(payload: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = payload
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(value.to_owned());
        }
    }
    None
}

/// Source-session link for a card created from an existing session. This is
/// deliberately separate from `session_id` (the card's own dispatch session):
/// a Backlog card created from a session must still dispatch normally when
/// it is later moved to Ready. A `session_id` create field is accepted as an
/// alias for the source link for callers that use that name.
fn payload_source_session_id(payload: &Value) -> Option<String> {
    payload_string_field(
        payload,
        &[
            "source_session_id",
            "sourceSessionId",
            "origin_session_id",
            "linked_session_id",
            "source_session",
            "session_id",
        ],
    )
}

fn payload_source_card_id(payload: &Value) -> Option<String> {
    payload_string_field(
        payload,
        &[
            "source_card_id",
            "sourceCardId",
            "origin_card_id",
            "created_from_card_id",
            "from_card_id",
        ],
    )
}

async fn create_card(
    State(state): State<AppState>,
    user: AuthUser,
    Json(payload): Json<Value>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    let mut project_id = payload
        .get("project_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if title.is_empty() {
        return Err(bad_request("title is required"));
    }
    // Bearer tokens are scoped to one project: a missing project_id means
    // the token's project, a foreign one is a hard 403.
    if let Some(scope) = &user.api_token {
        if project_id.is_empty() {
            project_id = scope.project_id.clone();
        } else if project_id != scope.project_id {
            return Err(forbidden());
        }
    }
    if project_id.is_empty() {
        return Err(not_found());
    }

    let project_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_one(&state.pool)
        .await
        .map_err(internal_error)?;
    if project_exists == 0 {
        return Err(not_found());
    }

    let list_id: String = match payload.get("list_id").and_then(Value::as_str) {
        Some(requested) if !requested.trim().is_empty() => {
            let row = sqlx::query("SELECT project_id FROM lists WHERE id = ?")
                .bind(requested)
                .fetch_optional(&state.pool)
                .await
                .map_err(internal_error)?;
            let Some(row) = row else {
                return Err(bad_request("list not found"));
            };
            let list_project_id: String = row.get("project_id");
            if list_project_id != project_id {
                return Err(bad_request("list does not belong to project"));
            }
            requested.to_owned()
        }
        _ if payload
            .get("list_kind")
            .or_else(|| payload.get("kind"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        => {
            let kind_raw = payload
                .get("list_kind")
                .or_else(|| payload.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (resolved, _kind) = resolve_chat_list(
                &state.pool,
                &project_id,
                &normalize_list_kind(kind_raw),
            )
            .await
            .map_err(internal_error)?
            .ok_or_else(|| bad_request("list not found"))?;
            resolved
        }
        _ => {
            let row = sqlx::query_scalar::<_, String>(
                "SELECT id FROM lists WHERE project_id = ? AND kind = 'backlog' \
                 ORDER BY position ASC LIMIT 1",
            )
            .bind(&project_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal_error)?;
            let Some(id) = row else {
                return Err(bad_request("project has no backlog list"));
            };
            id
        }
    };

    let description = payload
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let priority_raw = payload
        .get("priority")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let priority = if priority_raw.is_empty() {
        "medium".to_owned()
    } else {
        priority_raw
    };
    let labels_value = payload.get("labels").cloned().unwrap_or_else(|| json!([]));
    let labels = if labels_value.is_array() {
        labels_value.to_string()
    } else if labels_value.is_null() {
        "[]".to_owned()
    } else {
        labels_value.to_string()
    };

    let max_position: Option<f64> =
        sqlx::query_scalar("SELECT MAX(position) FROM cards WHERE list_id = ?")
            .bind(&list_id)
            .fetch_one(&state.pool)
            .await
            .map_err(internal_error)?;
    let position = max_position.map(|max| max + 1.0).unwrap_or(0.0);

    let id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();

    let source_session_id = payload_source_session_id(&payload);
    let source_card_id = payload_source_card_id(&payload);
    // A model may be picked for the ticket itself, as well as (or instead
    // of) pinning an agent: `provider_id`/`model_provider_id` +
    // `model_id` (+ optional `variant`), or a combined `model` value.
    // Provider and model must be set together (or both omitted).
    let card_model = resolve_card_model(&payload, CardModelSelection::default())
        .map_err(|message| bad_request(&message))?;
    let pinned_input =
        parse_pinned_agent_input(&payload).map_err(|message| bad_request(&message))?;
    let pinned_agent_id = resolve_created_card_pin(&state, &project_id, pinned_input)
        .await
        .map_err(PinResolutionError::into_http)?;

    let (ticket_seq, ticket_key) = allocate_ticket_key(&state.pool, &project_id)
        .await
        .map_err(internal_error)?;

    sqlx::query(
        "INSERT INTO cards \
         (id, project_id, list_id, title, description, priority, labels, position, \
          pinned_agent_id, agent_id, session_id, worktree_dir, branch, attempts, last_error, \
          created_by, created_at, updated_at, source_session_id, source_card_id, ticket_seq, ticket_key, \
          model_provider_id, model_id, model_variant) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, NULL, 0, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&project_id)
    .bind(&list_id)
    .bind(&title)
    .bind(&description)
    .bind(&priority)
    .bind(&labels)
    .bind(position)
    .bind(&pinned_agent_id)
    .bind(if user.is_api_token() {
        None::<String>
    } else {
        Some(user.id.clone())
    })
    .bind(&now)
    .bind(&now)
    .bind(&source_session_id)
    .bind(&source_card_id)
    .bind(ticket_seq)
    .bind(&ticket_key)
    .bind(&card_model.provider_id)
    .bind(&card_model.model_id)
    .bind(&card_model.variant)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;

    if card_list_kind(&state.pool, &list_id).await?.as_deref() == Some("ready") {
        maybe_surface_workflow_setup_prompt(&state, &project_id, &id).await;
    }
    if card_list_kind(&state.pool, &list_id).await?.as_deref() == Some("review") {
        maybe_surface_review_setup_prompt(&state, &project_id, &id).await;
    }
    let row = fetch_card_row(&state.pool, &id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(internal_error("card disappeared after insert"));
    };
    publish_board_changed(&state, &project_id, Some(&id));
    Ok((
        StatusCode::CREATED,
        Json(card_json_with_agent(&state.pool, &row).await?),
    ))
}

async fn get_card(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_project_id: String = row.get("project_id");
    user.require_project_scope(&card_project_id)?;
    Ok(Json(card_json_with_agent(&state.pool, &row).await?))
}

async fn patch_card(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };

    let project_id: String = row.get("project_id");
    user.require_project_scope(&project_id)?;
    let card_id: String = row.get("id");
    // Old state, captured before the payload is merged: re-pinning the
    // agent / changing the ticket model on a pending-acceptance or Blocked
    // card (or dragging a Blocked card back to Ready) abandons the old
    // session so the next tick redispatches instead of bouncing back.
    let old_list_id: String = row.get("list_id");
    let old_list_kind = card_list_kind(&state.pool, &old_list_id).await?;
    let old_session_id: Option<String> = row
        .get::<Option<String>, _>("session_id")
        .filter(|s| !s.trim().is_empty());
    let old_session_seen_active: i64 = row
        .try_get::<Option<i64>, _>("session_seen_active")
        .ok()
        .flatten()
        .unwrap_or(0);
    // Manual landing-pill updates (the orchestrator recording that a
    // failed automatic landing actually landed in another commit, or
    // correcting the pill): `landing_status` (landed|failed|null;
    // "landing" is job-owned), `landing_commit`, `landing_branch`.
    // Card-scoped dispatch tokens may not fabricate landing state —
    // only cookie users and project-scoped coordinator tokens may set
    // these fields.
    let landing_present = payload.get("landing_status").is_some()
        || payload.get("landing_commit").is_some()
        || payload.get("landing_branch").is_some();
    let current_landing_status: Option<String> = row
        .try_get::<Option<String>, _>("landing_status")
        .ok()
        .flatten();
    let mut landing_status: Option<String> = current_landing_status.clone();
    let mut landing_commit: Option<String> = row
        .try_get::<Option<String>, _>("landing_commit")
        .ok()
        .flatten();
    let mut landing_branch: Option<String> = row
        .try_get::<Option<String>, _>("landing_branch")
        .ok()
        .flatten();
    let mut permission_pending: i64 = row
        .try_get::<Option<i64>, _>("permission_pending")
        .ok()
        .flatten()
        .unwrap_or(0);
    let mut permission_request_id: Option<String> = row
        .try_get::<Option<String>, _>("permission_request_id")
        .ok()
        .flatten();
    // Seen-active is per in_progress residency: entering or leaving
    // In Progress resets it (computed against the final list below),
    // so a manually moved-back card is not instantly reconciled.
    let mut session_seen_active: i64 = old_session_seen_active;
    if landing_present {
        if let Some(scope) = &user.api_token {
            if scope.card_id.is_some() {
                return Err(forbidden());
            }
        }
        if current_landing_status.as_deref() == Some("landing") {
            return Err(conflict("landing already in progress"));
        }
        if let Some(value) = payload.get("landing_status") {
            landing_status = parse_landing_status_field(value).map_err(|m| bad_request(&m))?;
        }
        if let Some(value) = payload.get("landing_commit") {
            if let Some(parsed) =
                parse_landing_text_field(value, "landing_commit").map_err(|m| bad_request(&m))?
            {
                landing_commit = parsed;
            }
        }
        if let Some(value) = payload.get("landing_branch") {
            if let Some(parsed) =
                parse_landing_text_field(value, "landing_branch").map_err(|m| bad_request(&m))?
            {
                landing_branch = parsed;
            }
        }
    }
    let mut title: String = row.get("title");
    let mut description: String = row.get("description");
    let mut priority: String = row.get("priority");
    let mut labels: String = row.get("labels");
    let mut list_id: String = row.get("list_id");
    let mut position: f64 = row.get("position");
    let mut pinned_agent_id: Option<String> = row.get("pinned_agent_id");
    let old_pinned_agent_id = pinned_agent_id.clone();
    let mut source_session_id: Option<String> = row.get("source_session_id");
    let mut source_card_id: Option<String> = row.get("source_card_id");
    // Ticket-picked model: merged with the stored pick (so a payload may
    // set just `model_id`/`variant`) and validated as a pair. Explicit
    // nulls/empty strings clear components; clearing provider or model
    // without the other is a 400, clearing both removes the pick.
    let mut card_model = card_model_from_row(&row);
    let old_card_model = card_model.clone();
    if let Some(update) = payload_card_model_update(&payload).map_err(|m| bad_request(&m))? {
        card_model =
            validate_card_model(update.apply_to(card_model)).map_err(|m| bad_request(&m))?;
    }

    if let Some(value) = payload_source_session_id(&payload) {
        source_session_id = Some(value);
    } else if payload.get("source_session_id").is_some_and(Value::is_null) {
        source_session_id = None;
    }
    if let Some(value) = payload_source_card_id(&payload) {
        source_card_id = Some(value);
    } else if payload.get("source_card_id").is_some_and(Value::is_null) {
        source_card_id = None;
    }

    if let Some(value) = payload.get("title") {
        if value.is_null() {
            // ignore null title
        } else {
            let new_title = value.as_str().unwrap_or_default().trim().to_owned();
            if new_title.is_empty() {
                return Err(bad_request("title must not be empty"));
            }
            title = new_title;
        }
    }
    if let Some(value) = payload.get("description") {
        if let Some(text) = value.as_str() {
            description = text.to_owned();
        } else if value.is_null() {
            description = String::new();
        }
    }
    if let Some(value) = payload.get("priority") {
        if let Some(text) = value.as_str() {
            if !text.trim().is_empty() {
                priority = text.trim().to_owned();
            }
        }
    }
    if let Some(value) = payload.get("labels") {
        if value.is_null() {
            labels = "[]".to_owned();
        } else {
            labels = value.to_string();
        }
    }
    if let Some(value) = payload.get("list_id") {
        if !value.is_null() {
            let requested = value.as_str().unwrap_or_default().trim().to_owned();
            let list_row = sqlx::query("SELECT project_id FROM lists WHERE id = ?")
                .bind(&requested)
                .fetch_optional(&state.pool)
                .await
                .map_err(internal_error)?;
            let Some(list_row) = list_row else {
                return Err(bad_request("list not found"));
            };
            let list_project_id: String = list_row.get("project_id");
            if list_project_id != project_id {
                return Err(bad_request("list does not belong to project"));
            }
            list_id = requested;
        }
    }
    // `list_kind` (used by `board move <id> <kind>`): resolve within the
    // card's own project and append at the end of the target list.
    if let Some(value) = payload
        .get("list_kind")
        .or_else(|| payload.get("kind"))
        .or_else(|| payload.get("to"))
    {
        if !value.is_null() {
            let raw = value.as_str().unwrap_or_default();
            if raw.trim().is_empty() {
                return Err(bad_request("list not found"));
            }
            let (resolved, _resolved_kind) =
                resolve_chat_list(&state.pool, &project_id, &normalize_list_kind(raw))
                    .await
                    .map_err(internal_error)?
                    .ok_or_else(|| bad_request("list not found"))?;
            if resolved != list_id {
                position = chat_max_position(&state.pool, &resolved)
                    .await
                    .map_err(internal_error)?;
                list_id = resolved;
            }
        }
    }
    if let Some(value) = payload.get("position") {
        if let Some(number) = value.as_f64() {
            position = number;
        }
    }
    // Sync file-defined agents so a slug from a just-created .md file
    // resolves without the caller having listed agents first.
    if payload.get("pinned_agent_id").is_some()
        || payload.get("pinned_agent_slug").is_some()
        || payload.get("agent_slug").is_some()
    {
        sync_project_agent_files_best_effort(&state, &project_id).await;
    }
    if let Some(value) = payload.get("pinned_agent_id") {
        if value.is_null() {
            pinned_agent_id = None;
        } else if let Some(text) = value.as_str() {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                pinned_agent_id = None;
            } else if trimmed.eq_ignore_ascii_case("build") {
                pinned_agent_id = Some("build".to_owned());
            } else {
                let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE id = ?")
                    .bind(trimmed)
                    .fetch_one(&state.pool)
                    .await
                    .map_err(internal_error)?;
                if exists == 0 {
                    // Accept a slug in this field too (resolve within the
                    // card's project) before rejecting it as unknown.
                    let by_slug: Option<String> = sqlx::query_scalar(
                        "SELECT id FROM agents WHERE project_id = ? AND slug = ?",
                    )
                    .bind(&project_id)
                    .bind(trimmed)
                    .fetch_optional(&state.pool)
                    .await
                    .map_err(internal_error)?;
                    match by_slug {
                        Some(id) => pinned_agent_id = Some(id),
                        None => return Err(bad_request("unknown agent")),
                    }
                } else {
                    pinned_agent_id = Some(trimmed.to_owned());
                }
            }
        } else {
            return Err(bad_request("pinned_agent_id must be a string or null"));
        }
    }
    // `pinned_agent_slug` / `agent_slug` (used by `board assign <id> <slug>`).
    if let Some(value) = payload
        .get("pinned_agent_slug")
        .or_else(|| payload.get("agent_slug"))
    {
        if value.is_null() {
            pinned_agent_id = None;
        } else if let Some(text) = value.as_str() {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                pinned_agent_id = None;
            } else if trimmed.eq_ignore_ascii_case("build") {
                pinned_agent_id = Some("build".to_owned());
            } else {
                let by_slug: Option<String> =
                    sqlx::query_scalar("SELECT id FROM agents WHERE project_id = ? AND slug = ?")
                        .bind(&project_id)
                        .bind(trimmed)
                        .fetch_optional(&state.pool)
                        .await
                        .map_err(internal_error)?;
                if let Some(id) = by_slug {
                    pinned_agent_id = Some(id);
                } else {
                    let by_id: Option<String> =
                        sqlx::query_scalar("SELECT id FROM agents WHERE project_id = ? AND id = ?")
                            .bind(&project_id)
                            .bind(trimmed)
                            .fetch_optional(&state.pool)
                            .await
                            .map_err(internal_error)?;
                    if let Some(id) = by_id {
                        pinned_agent_id = Some(id);
                    } else {
                        // Built-in / OpenCode-only slug: materialise it like
                        // the coordinator-chat assign action does.
                        match materialize_opencode_agent(&state, &project_id, trimmed).await {
                            Ok(id) => pinned_agent_id = Some(id),
                            Err(_) => return Err(bad_request("unknown agent")),
                        }
                    }
                }
            }
        } else {
            return Err(bad_request("agent_slug must be a string or null"));
        }
    }
    // A pin may only be set to an enabled agent: a disabled pin would be
    // silently ignored at dispatch, so reject it instead of storing it.
    let pin_field_present = payload.get("pinned_agent_id").is_some()
        || payload.get("pinned_agent_slug").is_some()
        || payload.get("agent_slug").is_some();
    if pin_field_present {
        if let Some(agent_id) = pinned_agent_id.as_deref() {
            if agent_id != "build" {
                let enabled: Option<i64> =
                    sqlx::query_scalar("SELECT enabled FROM agents WHERE id = ?")
                        .bind(agent_id)
                        .fetch_optional(&state.pool)
                        .await
                        .map_err(internal_error)?;
                if enabled == Some(0) {
                    return Err(bad_request("agent is disabled"));
                }
            }
        }
    }

    // A manual "landed" marking mirrors a successful automatic
    // landing: the card moves to Done (and its tokens die below). The
    // outcome comment is posted before the UPDATE so observers never
    // see "landed" (or a newly-failed pill) without its explanation.
    if landing_present && landing_status.as_deref() == Some("landed") {
        if current_landing_status.as_deref() != Some("landed") {
            let reason = payload
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            post_outcome_comment(
                &state.pool,
                &card_id,
                &landed_comment_body(&landing_commit, &landing_branch, reason),
            )
            .await;
        }
        list_id = list_id_for_kind(&state.pool, &project_id, "done")
            .await?
            .ok_or_else(|| internal_error("done list missing"))?;
        permission_pending = 0;
        permission_request_id = None;
    } else if landing_present
        && landing_status.as_deref() == Some("failed")
        && current_landing_status.as_deref() != Some("failed")
    {
        let reason = payload
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        post_outcome_comment(&state.pool, &card_id, &landing_failed_comment_body(reason)).await;
    }

    // Abandon the old session when the change makes it stale: a new pin or
    // ticket model on a Ready-pending-acceptance / Blocked card, or a
    // manual Blocked -> Ready move (drag retry). Mirrors retry_card.
    let new_list_kind = card_list_kind(&state.pool, &list_id).await?;
    if (old_list_kind.as_deref() == Some("in_progress"))
        != (new_list_kind.as_deref() == Some("in_progress"))
    {
        session_seen_active = 0;
    }
    let pin_changed = pinned_agent_id != old_pinned_agent_id;
    let model_changed = card_model != old_card_model;
    let pending_acceptance = old_list_kind.as_deref() == Some("ready")
        && old_session_id.is_some()
        && old_session_seen_active == 0;
    let was_blocked = old_list_kind.as_deref() == Some("blocked");
    let abandon_reason = if was_blocked && new_list_kind.as_deref() == Some("ready") {
        Some("moved from Blocked back to Ready")
    } else if (pin_changed || model_changed) && pending_acceptance {
        Some("agent pin or ticket model changed while pending acceptance")
    } else if (pin_changed || model_changed) && was_blocked {
        Some("agent pin or ticket model changed while Blocked")
    } else {
        None
    };
    let abandon_session = abandon_reason.is_some();
    if let (Some(reason), Some(old_session_id)) = (abandon_reason, old_session_id.as_deref()) {
        cancel_pending_forms_best_effort(&state, old_session_id).await;
        // Abandoning a session must also stop its descendant subagent
        // sessions, or they keep writing into the old worktree while
        // the card is redispatched into a fresh one.
        if let Err(err) = interrupt_session_tree(&state, old_session_id).await {
            tracing::warn!("upstream interrupt failed for abandoned session {old_session_id}: {err}");
        }
        revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
        post_outcome_comment(
            &state.pool,
            &card_id,
            &format!(
                "Abandoned session {old_session_id} ({reason}); the card will be redispatched on the next coordinator tick."
            ),
        )
        .await;
    }

    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET title = ?, description = ?, priority = ?, labels = ?, \
         list_id = ?, position = ?, pinned_agent_id = ?, updated_at = ?, \
         source_session_id = ?, source_card_id = ?, \
         model_provider_id = ?, model_id = ?, model_variant = ?, \
         landing_status = ?, landing_commit = ?, landing_branch = ?, \
         permission_pending = ?, permission_request_id = ?, \
         session_seen_active = ? WHERE id = ?",
    )
    .bind(&title)
    .bind(&description)
    .bind(&priority)
    .bind(&labels)
    .bind(&list_id)
    .bind(position)
    .bind(&pinned_agent_id)
    .bind(&now)
    .bind(&source_session_id)
    .bind(&source_card_id)
    .bind(&card_model.provider_id)
    .bind(&card_model.model_id)
    .bind(&card_model.variant)
    .bind(&landing_status)
    .bind(&landing_commit)
    .bind(&landing_branch)
    .bind(permission_pending)
    .bind(&permission_request_id)
    .bind(session_seen_active)
    .bind(&card_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    reset_card_review_generation(
        &state.pool,
        &card_id,
        old_list_kind.as_deref() != Some("review")
            && new_list_kind.as_deref() == Some("review"),
        old_list_kind.as_deref() == Some("review")
            && new_list_kind.as_deref() != Some("review"),
    )
    .await
    .map_err(internal_error)?;

    // Abandoned session: clear every dispatch/permission field so the next
    // tick sees a clean Ready/Blocked card and redispatches.
    if abandon_session {
        sqlx::query(
            "UPDATE cards SET session_id = NULL, dispatched_at = NULL, \
             session_seen_active = 0, last_error = NULL, dispatch_warning = NULL, \
             permission_pending = 0, permission_request_id = NULL, \
             updated_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    }

    // Ending the card's work via a manual move to Done/Blocked also
    // stops the session tree (descendants included): leaving writers
    // running in a worktree the board has moved on from is exactly
    // how orphaned subagents clobber later attempts. Best-effort —
    // the move itself must not fail on an upstream hiccup. (The
    // coordinator's own question-driven Blocked moves are direct DB
    // updates, not this handler, so paused sessions stay resumable.)
    if !abandon_session
        && old_list_id != list_id
        && matches!(new_list_kind.as_deref(), Some("done" | "blocked"))
        && !matches!(old_list_kind.as_deref(), Some("done" | "blocked"))
    {
        if let Some(old_session_id) = old_session_id.as_deref() {
            if let Err(err) = interrupt_session_tree(&state, old_session_id).await {
                tracing::warn!("upstream interrupt failed for session {old_session_id}: {err}");
            }
        }
        sqlx::query(
            "UPDATE cards SET live_child_sessions = '[]', updated_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    }

    // Tokens for this card die when it reaches Done/Blocked, whoever moved it.
    if let Ok(Some(kind)) = card_list_kind(&state.pool, &list_id).await {
        if matches!(kind.as_str(), "done" | "blocked") {
            revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
        }
    }

    if new_list_kind.as_deref() == Some("ready") {
        maybe_surface_workflow_setup_prompt(&state, &project_id, &card_id).await;
    }
    if new_list_kind.as_deref() == Some("review") {
        maybe_surface_review_setup_prompt(&state, &project_id, &card_id).await;
    }

    let updated = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(updated) = updated else {
        return Err(not_found());
    };
    let updated_project_id: String = updated.get("project_id");
    publish_board_changed(&state, &updated_project_id, Some(&card_id));
    Ok(Json(card_json_with_agent(&state.pool, &updated).await?))
}

/// Tick one checklist item on/off, persisting the change back into the
/// saved Markdown description. Body: `{ "index": N, "checked": bool }`
/// (`done`/`completed` accepted as aliases for `checked`; omitting it
/// flips the current state). This is the endpoint a future
/// `board update` CLI (and the drawer's clickable preview checkboxes)
/// uses to tick items off.
async fn toggle_card_checklist(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let index_value = payload
        .get("index")
        .or_else(|| payload.get("item_index"))
        .or_else(|| payload.get("item"));
    let Some(index) = index_value
        .and_then(Value::as_u64)
        .or_else(|| index_value.and_then(Value::as_i64).map(|n| n as u64))
    else {
        return Err(bad_request("index is required"));
    };
    let index = index as usize;
    let requested = payload
        .get("checked")
        .or_else(|| payload.get("done"))
        .or_else(|| payload.get("completed"))
        .and_then(Value::as_bool);
    let description: String = row.get("description");
    let updated_description = match requested {
        Some(checked) => set_checklist_item_checked(&description, index, checked),
        None => toggle_checklist_item(&description, index),
    };
    let Some(updated_description) = updated_description else {
        return Err(bad_request("checklist index out of range"));
    };
    let now = Utc::now().to_rfc3339();
    sqlx::query("UPDATE cards SET description = ?, updated_at = ? WHERE id = ?")
        .bind(&updated_description)
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    let updated = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(updated) = updated else {
        return Err(not_found());
    };
    let project_id: String = updated.get("project_id");
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(card_json_with_agent(&state.pool, &updated).await?))
}

async fn delete_card(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let existing = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let project_id: Option<String> = existing.as_ref().map(|row| row.get("project_id"));
    let card_id: String = existing
        .as_ref()
        .map(|row| row.get::<String, _>("id"))
        .unwrap_or(card_id);
    // Deleting a card ends its work: stop the session tree so no
    // orphaned subagent keeps writing into the abandoned worktree.
    let existing_session_id: Option<String> = existing
        .as_ref()
        .and_then(|row| row.try_get::<Option<String>, _>("session_id").ok().flatten())
        .filter(|s| !s.trim().is_empty());
    if let Some(session_id) = existing_session_id.as_deref() {
        if let Err(err) = interrupt_session_tree(&state, session_id).await {
            tracing::warn!("upstream interrupt failed for session {session_id}: {err}");
        }
    }
    let result = sqlx::query("DELETE FROM cards WHERE id = ?")
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    if result.rows_affected() == 0 {
        return Err(not_found());
    }
    if let Some(project_id) = project_id.as_deref() {
        publish_board_changed(&state, project_id, Some(&card_id));
    }
    Ok(Json(json!({ "status": "ok" })))
}

async fn opencode_health(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(state.oc_get("/api/info").await?))
}

async fn opencode_default_model(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    Ok(Json(state.oc_get("/api/model/default").await?))
}

async fn sync_projects(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let upstream = state.oc_get("/api/project").await?;
    let entries: Vec<Value> = if let Some(array) = upstream.as_array() {
        array.clone()
    } else if let Some(array) = upstream.get("data").and_then(Value::as_array) {
        array.clone()
    } else {
        Vec::new()
    };

    let mut synced: usize = 0;
    let mut skipped: usize = 0;
    let mut touched_ids: Vec<String> = Vec::new();
    for entry in &entries {
        let Some(canonical_raw) = entry
            .get("canonical")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            skipped += 1;
            continue;
        };
        let canonical_path = canonicalize_or_normalize(Path::new(canonical_raw));
        let under_root = state
            .project_roots
            .iter()
            .any(|root| canonical_path.starts_with(canonicalize_or_normalize(root)));
        if !under_root {
            skipped += 1;
            continue;
        }
        let directory = canonical_path.display().to_string();
        let name = canonical_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| directory.clone());
        let oc_id = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let existing_id: Option<String> =
            sqlx::query_scalar("SELECT id FROM projects WHERE directory = ?")
                .bind(&directory)
                .fetch_optional(&state.pool)
                .await
                .map_err(internal_error)?;
        let new_id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO projects (id, name, directory, opencode_project_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT(directory) DO UPDATE SET name = excluded.name, \
               opencode_project_id = excluded.opencode_project_id, \
               updated_at = excluded.updated_at",
        )
        .bind(&new_id)
        .bind(&name)
        .bind(&directory)
        .bind(&oc_id)
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
        if existing_id.is_none() {
            seed_project_lists(&state.pool, &new_id, &now).await?;
        }
        touched_ids.push(existing_id.clone().unwrap_or_else(|| new_id.clone()));
        synced += 1;
    }
    for touched_id in &touched_ids {
        publish_board_changed(&state, touched_id, None);
    }
    Ok(Json(json!({ "synced": synced, "skipped": skipped })))
}

async fn project_opencode_passthrough(
    state: &AppState,
    project_id: &str,
    path: &str,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(project_id).await? {
        return Err(not_found());
    }
    Ok(Json(state.oc_get(path).await?))
}

async fn project_opencode_agents(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // The host `/api/agent` API is directory-scoped by header, not query
    // parameter: without `x-opencode-directory` it only lists host-global
    // agents and silently omits the project's `.opencode/agents/*.md` files.
    let Some(directory) = state.project_directory(&project_id).await? else {
        return Err(not_found());
    };
    Ok(Json(
        state
            .oc_get_value_in_directory("/api/agent", Some(&directory))
            .await
            .map_err(bad_gateway)?,
    ))
}

async fn project_opencode_models(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    project_opencode_passthrough(&state, &project_id, "/api/model").await
}

async fn project_opencode_providers(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    project_opencode_passthrough(&state, &project_id, "/api/provider").await
}

async fn fetch_opencode_agents(
    state: &AppState,
    directory: Option<&str>,
) -> Result<Vec<Value>, String> {
    let upstream = state
        .oc_get_value_in_directory("/api/agent", directory)
        .await?;
    if let Some(array) = upstream.as_array() {
        return Ok(array.clone());
    }
    if let Some(array) = upstream.get("data").and_then(Value::as_array) {
        return Ok(array.clone());
    }
    if upstream.is_null() {
        return Ok(Vec::new());
    }
    Err("opencode agent response missing data array".to_owned())
}

fn parse_agent_model(entry: &Value) -> (Option<String>, Option<String>, Option<String>) {
    fn cleaned(value: Option<&str>) -> Option<String> {
        value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
    }
    match entry.get("model") {
        Some(Value::Object(model)) => {
            let provider = cleaned(
                model
                    .get("providerID")
                    .and_then(Value::as_str)
                    .or_else(|| model.get("providerId").and_then(Value::as_str))
                    .or_else(|| model.get("provider_id").and_then(Value::as_str)),
            );
            let model_id = cleaned(
                model
                    .get("id")
                    .and_then(Value::as_str)
                    .or_else(|| model.get("modelID").and_then(Value::as_str))
                    .or_else(|| model.get("modelId").and_then(Value::as_str))
                    .or_else(|| model.get("model_id").and_then(Value::as_str)),
            );
            let variant = cleaned(model.get("variant").and_then(Value::as_str));
            (provider, model_id, variant)
        }
        Some(Value::String(text)) => {
            let (base, variant) = match text.split_once('#') {
                Some((base, v)) => (base, cleaned(Some(v))),
                None => (text.as_str(), None),
            };
            if let Some((provider, model)) = base.split_once('/') {
                (cleaned(Some(provider)), cleaned(Some(model)), variant)
            } else {
                (None, cleaned(Some(base)), variant)
            }
        }
        _ => (None, None, None),
    }
}

async fn materialize_opencode_agent(
    state: &AppState,
    project_id: &str,
    slug: &str,
) -> Result<String, (StatusCode, Json<Value>)> {
    let slug = slug.trim();
    if slug.is_empty() {
        return Err(bad_request("slug is required"));
    }
    let Some(directory) = state.project_directory(project_id).await? else {
        return Err(not_found());
    };
    let entries = fetch_opencode_agents(state, Some(&directory))
        .await
        .map_err(bad_gateway)?;
    let Some(entry) = entries
        .iter()
        .find(|e| e.get("id").and_then(Value::as_str) == Some(slug))
    else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("agent not found: {slug}") })),
        ));
    };
    let duplicate: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE project_id = ? AND slug = ?")
            .bind(project_id)
            .bind(slug)
            .fetch_one(&state.pool)
            .await
            .map_err(internal_error)?;
    if duplicate > 0 {
        return Err(conflict("agent slug already exists"));
    }
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| slug.to_owned());
    let description = entry
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mode = entry
        .get("mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "primary".to_owned());
    let (provider_id, model_id, variant) = parse_agent_model(entry);
    let system = entry
        .get("system")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let color = entry
        .get("color")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let file_path: Option<String> = None;
    let id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let result = sqlx::query(
        "INSERT INTO agents \
         (id, project_id, slug, name, description, mode, provider_id, model_id, variant, \
          system, color, steps, tags, max_concurrent, enabled, file_path, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, '[]', 3, 1, ?, ?, ?)",
    )
    .bind(&id)
    .bind(project_id)
    .bind(slug)
    .bind(&name)
    .bind(&description)
    .bind(&mode)
    .bind(&provider_id)
    .bind(&model_id)
    .bind(&variant)
    .bind(&system)
    .bind(&color)
    .bind(file_path)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    if let Err(err) = result {
        if err.to_string().contains("UNIQUE") {
            return Err(conflict("agent slug already exists"));
        }
        return Err(internal_error(err));
    }
    Ok(id)
}

/// Board-managed agents are removed: every agent definition lives in a
/// file (project `.opencode/agents/*.md`, plus OpenCode builtins/global
/// agents discovered upstream). The board only keeps a read-model cache
/// of those definitions for the picker/dispatch, so the former write
/// endpoints are permanent 410 stubs — editing the `.md` file (in an
/// editor/OpenCode, then Sync) is the only way to change an agent.
fn gone_agents_removed() -> (StatusCode, Json<Value>) {
    (
        StatusCode::GONE,
        Json(json!({
            "error": "board-managed agents removed: agents are defined by .opencode/agents/*.md files; edit the file instead"
        })),
    )
}

async fn create_agent(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Json(_payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    user.require_project_scope(&project_id)?;
    let _ = &state;
    Err(gone_agents_removed())
}

async fn import_opencode_agent(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Json(_payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    user.require_project_scope(&project_id)?;
    let _ = &state;
    Err(gone_agents_removed())
}

async fn clone_agent(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath((project_id, _agent_id)): AxumPath<(String, String)>,
    Json(_payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    user.require_project_scope(&project_id)?;
    let _ = &state;
    Err(gone_agents_removed())
}

async fn patch_agent(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath((project_id, _agent_id)): AxumPath<(String, String)>,
    Json(_payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    user.require_project_scope(&project_id)?;
    let _ = &state;
    Err(gone_agents_removed())
}

async fn delete_agent(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath((project_id, _agent_id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    user.require_project_scope(&project_id)?;
    let _ = &state;
    Err(gone_agents_removed())
}

/// A parsed `.opencode/agents/<slug>.md` definition (PR: file-defined agents).
struct ParsedAgentFile {
    description: String,
    mode: String,
    provider_id: Option<String>,
    model_id: Option<String>,
    variant: Option<String>,
    color: Option<String>,
    steps: Option<i64>,
    enabled: i64,
    max_concurrent: i64,
    system: String,
}

fn strip_yaml_scalar(raw: &str) -> String {
    let value = raw.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        value[1..value.len() - 1].replace("''", "'")
    } else {
        value.to_owned()
    }
}

/// Parse the simple YAML-frontmatter subset OpenCode agent files use:
/// top-level scalar keys plus a `permissions:` list of action/resource/effect
/// maps. Anything else is ignored, mirroring the tolerant upstream parsing.
fn parse_agent_markdown(content: &str) -> Result<ParsedAgentFile, String> {
    let lines: Vec<&str> = content.lines().collect();
    if lines.first().map(|line| line.trim()) != Some("---") {
        return Err("missing frontmatter opening ---".to_owned());
    }
    let close = lines[1..]
        .iter()
        .position(|line| line.trim() == "---")
        .map(|index| index + 1)
        .ok_or_else(|| "unterminated frontmatter: missing closing ---".to_owned())?;

    let mut description = String::new();
    let mut mode: Option<String> = None;
    let mut model: Option<String> = None;
    let mut color: Option<String> = None;
    let mut steps: Option<i64> = None;
    let mut disabled = false;
    let mut max_concurrent: Option<i64> = None;
    let mut permissions: Vec<(Option<String>, Option<String>, Option<String>)> = Vec::new();
    let mut current: Option<(Option<String>, Option<String>, Option<String>)> = None;
    let mut in_permissions = false;

    for line in &lines[1..close] {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let is_item = trimmed == "-" || trimmed.starts_with("- ");
        if in_permissions && (is_item || line.starts_with(|c: char| c.is_whitespace())) {
            let body = trimmed.strip_prefix('-').unwrap_or(trimmed).trim();
            if is_item {
                if let Some(item) = current.take() {
                    permissions.push(item);
                }
                current = Some((None, None, None));
            }
            if let Some((key, value)) = body.split_once(':') {
                let slot = current.get_or_insert((None, None, None));
                match key.trim() {
                    "action" => slot.0 = Some(strip_yaml_scalar(value)),
                    "resource" => slot.1 = Some(strip_yaml_scalar(value)),
                    "effect" => slot.2 = Some(strip_yaml_scalar(value)),
                    _ => {}
                }
            }
            continue;
        }
        if let Some(item) = current.take() {
            permissions.push(item);
        }
        in_permissions = false;
        if let Some((key, value)) = trimmed.split_once(':') {
            match key.trim() {
                "description" => description = strip_yaml_scalar(value),
                "mode" => {
                    let parsed = strip_yaml_scalar(value);
                    if !parsed.is_empty() {
                        mode = Some(parsed);
                    }
                }
                "model" => {
                    let parsed = strip_yaml_scalar(value);
                    if !parsed.is_empty() {
                        model = Some(parsed);
                    }
                }
                "color" => {
                    let parsed = strip_yaml_scalar(value);
                    if !parsed.is_empty() {
                        color = Some(parsed);
                    }
                }
                "steps" => steps = value.trim().parse::<i64>().ok(),
                "disable" | "disabled" => {
                    disabled = matches!(
                        strip_yaml_scalar(value).to_lowercase().as_str(),
                        "true" | "yes" | "1"
                    );
                }
                "enabled" => {
                    disabled = matches!(
                        strip_yaml_scalar(value).to_lowercase().as_str(),
                        "false" | "no" | "0"
                    );
                }
                "max_concurrent" => max_concurrent = value.trim().parse::<i64>().ok(),
                "permissions" => in_permissions = true,
                _ => {}
            }
        }
    }
    if let Some(item) = current.take() {
        permissions.push(item);
    }

    // Frontmatter permissions are OpenCode's runtime concern; the board
    // read-model does not summarise them into a preset.
    let _ = &permissions;

    let (provider_id, model_id, variant) = match &model {
        Some(text) => parse_agent_model(&json!({ "model": text })),
        None => (None, None, None),
    };
    let system = lines[close + 1..]
        .join("\n")
        .trim_matches(['\n', '\r'])
        .to_owned();

    Ok(ParsedAgentFile {
        description,
        mode: mode.unwrap_or_else(|| "all".to_owned()),
        provider_id,
        model_id,
        variant,
        color,
        steps,
        enabled: if disabled { 0 } else { 1 },
        max_concurrent: max_concurrent.unwrap_or(3).max(1),
        system,
    })
}

#[derive(Default)]
struct AgentSyncReport {
    created: i64,
    updated: i64,
    errors: Vec<Value>,
    orphaned: Vec<Value>,
    agent_files: Vec<Value>,
}

/// Scan `<project>/.opencode/agents/*.md` and upsert the board's
/// read-model agent rows from the files (the single source of truth).
///
/// Every existing row for a slug tracks its file, keeping its DB id
/// stable across edits; the board never writes agent files. Deleted
/// files keep their row and surface as orphaned, never a silent delete.
/// Malformed files are reported per-file, never fatal.
async fn sync_project_agent_files(
    state: &AppState,
    project_id: &str,
    directory: &str,
) -> Result<AgentSyncReport, (StatusCode, Json<Value>)> {
    let mut report = AgentSyncReport::default();
    let agents_dir = Path::new(directory).join(".opencode").join("agents");
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&agents_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map(|ext| ext == "md").unwrap_or(false) {
                paths.push(path);
            }
        }
    }
    paths.sort();

    let mut present_slugs: HashSet<String> = HashSet::new();
    for path in &paths {
        let slug = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        present_slugs.insert(slug.clone());
        let file_path = path.display().to_string();
        let error_entry = |message: String| {
            json!({
                "slug": slug,
                "file_path": file_path,
                "status": "error",
                "error": message,
            })
        };
        if !valid_slug(&slug) {
            let entry = error_entry(format!("invalid agent slug: {slug}"));
            report.errors.push(entry.clone());
            report.agent_files.push(entry);
            continue;
        }
        let parsed = match std::fs::read_to_string(path)
            .map_err(|err| err.to_string())
            .and_then(|content| parse_agent_markdown(&content))
        {
            Ok(parsed) => parsed,
            Err(message) => {
                let entry = error_entry(message);
                report.errors.push(entry.clone());
                report.agent_files.push(entry);
                continue;
            }
        };

        let existing = sqlx::query(
            "SELECT * FROM agents WHERE project_id = ? AND slug = ?",
        )
        .bind(project_id)
        .bind(&slug)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?;

        let Some(row) = existing else {
            let now = Utc::now().to_rfc3339();
            sqlx::query(
                "INSERT INTO agents \
                 (id, project_id, slug, name, description, mode, provider_id, model_id, variant, \
                  system, color, steps, tags, max_concurrent, enabled, file_path, \
                  created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '[]', ?, ?, ?, ?, ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(project_id)
            .bind(&slug)
            .bind(&slug)
            .bind(&parsed.description)
            .bind(&parsed.mode)
            .bind(&parsed.provider_id)
            .bind(&parsed.model_id)
            .bind(&parsed.variant)
            .bind(&parsed.system)
            .bind(&parsed.color)
            .bind(parsed.steps)
            .bind(parsed.max_concurrent)
            .bind(parsed.enabled)
            .bind(&file_path)
            .bind(&now)
            .bind(&now)
            .execute(&state.pool)
            .await
            .map_err(internal_error)?;
            report.created += 1;
            report.agent_files.push(json!({
                "slug": slug,
                "file_path": file_path,
                "status": "synced",
                "error": Value::Null,
            }));
            continue;
        };

        let unchanged = row.get::<String, _>("description") == parsed.description
            && row.get::<String, _>("mode") == parsed.mode
            && row.get::<Option<String>, _>("provider_id") == parsed.provider_id
            && row.get::<Option<String>, _>("model_id") == parsed.model_id
            && row.get::<Option<String>, _>("variant") == parsed.variant
            && row.get::<String, _>("system") == parsed.system
            && row.get::<i64, _>("enabled") == parsed.enabled
            && row.get::<i64, _>("max_concurrent") == parsed.max_concurrent
            && row.get::<String, _>("name") == slug
            && row.get::<Option<String>, _>("color") == parsed.color
            && row.get::<Option<i64>, _>("steps") == parsed.steps
            && row.get::<Option<String>, _>("file_path").as_deref() == Some(file_path.as_str());
        if !unchanged {
            let now = Utc::now().to_rfc3339();
            let row_id: String = row.get("id");
            sqlx::query(
                "UPDATE agents SET name = ?, description = ?, mode = ?, provider_id = ?, model_id = ?, \
                 variant = ?, system = ?, color = ?, steps = ?, max_concurrent = ?, enabled = ?, \
                 file_path = ?, updated_at = ? WHERE id = ?",
            )
            .bind(&slug)
            .bind(&parsed.description)
            .bind(&parsed.mode)
            .bind(&parsed.provider_id)
            .bind(&parsed.model_id)
            .bind(&parsed.variant)
            .bind(&parsed.system)
            .bind(&parsed.color)
            .bind(parsed.steps)
            .bind(parsed.max_concurrent)
            .bind(parsed.enabled)
            .bind(&file_path)
            .bind(&now)
            .bind(&row_id)
            .execute(&state.pool)
            .await
            .map_err(internal_error)?;
            report.updated += 1;
        }
        report.agent_files.push(json!({
            "slug": slug,
            "file_path": file_path,
            "status": "synced",
            "error": Value::Null,
        }));
    }

    let file_rows =
        sqlx::query("SELECT slug FROM agents WHERE project_id = ? AND file_path IS NOT NULL")
            .bind(project_id)
            .fetch_all(&state.pool)
            .await
            .map_err(internal_error)?;
    for row in &file_rows {
        let slug: String = row.get("slug");
        if !present_slugs.contains(&slug) {
            report.orphaned.push(json!(slug));
        }
    }
    Ok(report)
}

async fn sync_agent_files(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    user.require_project_scope(&project_id)?;
    let Some(directory) = state.project_directory(&project_id).await? else {
        return Err(not_found());
    };
    let report = sync_project_agent_files(&state, &project_id, &directory).await?;
    publish_board_changed(&state, &project_id, None);
    Ok(Json(json!({
        "created": report.created,
        "updated": report.updated,
        "errors": report.errors,
        "orphaned": report.orphaned,
        "agent_files": report.agent_files,
    })))
}

async fn list_agents(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    user.require_project_scope(&project_id)?;
    let Some(directory) = state.project_directory(&project_id).await? else {
        return Err(not_found());
    };
    // File-defined agents appear instantly: sync .opencode/agents/*.md into
    // board rows before listing (best-effort per file; malformed files are
    // reported in agent_files rather than failing the list).
    let sync_report = sync_project_agent_files(&state, &project_id, &directory).await?;
    let rows =
        sqlx::query("SELECT * FROM agents WHERE project_id = ? ORDER BY created_at ASC, rowid ASC")
            .bind(&project_id)
            .fetch_all(&state.pool)
            .await
            .map_err(internal_error)?;
    // The import list is directory-scoped (project-local agents included) and
    // de-duplicated against the project's DB agents by slug, so an already
    // imported agent is not offered again.
    let existing_slugs: HashSet<String> = rows
        .iter()
        .map(|row| row.get::<String, _>("slug"))
        .collect();
    let opencode_agents = fetch_opencode_agents(&state, Some(&directory))
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| match entry.get("id").and_then(Value::as_str) {
            Some(id) => !existing_slugs.contains(id),
            None => true,
        })
        .collect::<Vec<Value>>();
    Ok(Json(json!({
        "agents": rows.iter().map(agent_json).collect::<Vec<Value>>(),
        "agent_files": sync_report.agent_files,
        "opencode_agents": opencode_agents,
        "builtins": [
            { "id": "build", "name": "Build", "mode": "primary" },
            { "id": "plan", "name": "Plan", "mode": "primary" },
            { "id": "general", "name": "General", "mode": "subagent" },
            { "id": "explore", "name": "Explore", "mode": "subagent" },
        ],
    })))
}

#[derive(Clone)]
struct DispatchCandidate {
    slug: String,
    agent_id: Option<String>,
    provider_id: Option<String>,
    model_id: Option<String>,
    variant: Option<String>,
    max_concurrent: i64,
    in_progress_count: i64,
}

impl DispatchCandidate {
    /// True when `name` (an agent slug or id) identifies this candidate.
    fn matches(&self, name: &str) -> bool {
        self.agent_id.as_deref() == Some(name) || self.slug == name
    }
}

async fn list_id_for_kind(
    pool: &SqlitePool,
    project_id: &str,
    kind: &str,
) -> Result<Option<String>, (StatusCode, Json<Value>)> {
    sqlx::query_scalar::<_, String>(
        "SELECT id FROM lists WHERE project_id = ? AND kind = ? \
         ORDER BY position ASC, rowid ASC LIMIT 1",
    )
    .bind(project_id)
    .bind(kind)
    .fetch_optional(pool)
    .await
    .map_err(internal_error)
}

async fn card_list_kind(
    pool: &SqlitePool,
    list_id: &str,
) -> Result<Option<String>, (StatusCode, Json<Value>)> {
    sqlx::query_scalar::<_, String>("SELECT kind FROM lists WHERE id = ?")
        .bind(list_id)
        .fetch_optional(pool)
        .await
        .map_err(internal_error)
}

async fn updated_card_json(
    state: &AppState,
    card_id: &str,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    card_json_with_agent(&state.pool, &row).await
}

/// Tolerate both real permission shapes: a bare array and
/// `{"location":{},"data":[...]}` (also a plain `{"data":[...]}`).
fn parse_permission_requests(value: &Value) -> Vec<Value> {
    if let Some(items) = value.as_array() {
        return items.clone();
    }
    if let Some(items) = value.get("data").and_then(Value::as_array) {
        return items.clone();
    }
    Vec::new()
}

fn permission_session_id(item: &Value) -> Option<&str> {
    item.get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| item.get("sessionId").and_then(Value::as_str))
        .or_else(|| item.get("session_id").and_then(Value::as_str))
}

fn permission_request_id(item: &Value) -> Option<&str> {
    item.get("id")
        .and_then(Value::as_str)
        .or_else(|| item.get("requestID").and_then(Value::as_str))
        .or_else(|| item.get("requestId").and_then(Value::as_str))
        .or_else(|| item.get("request_id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// Join a permission request's resources for display/comments: the real
/// `resources: [string]` array, plus the singular `resource` string/array
/// shape some fakes/upstreams use.
fn permission_resources_text(item: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(resources) = item.get("resources") {
        match resources {
            Value::Array(values) => {
                for value in values {
                    if let Some(text) = value.as_str() {
                        if !text.is_empty() {
                            parts.push(text.to_owned());
                        }
                    }
                }
            }
            Value::String(text) if !text.is_empty() => parts.push(text.clone()),
            _ => {}
        }
    }
    if let Some(resource) = item.get("resource") {
        match resource {
            Value::Array(values) => {
                for value in values {
                    if let Some(text) = value.as_str() {
                        if !text.is_empty() {
                            parts.push(text.to_owned());
                        }
                    }
                }
            }
            Value::String(text) if !text.is_empty() => parts.push(text.clone()),
            _ => {}
        }
    }
    parts.join(", ")
}

/// A dispatched session's location directory: its ticket worktree when
/// present, otherwise the project directory. `GET
/// /api/permission/request` is scoped upstream by this directory (via
/// the `x-opencode-directory` header), so an unscoped fetch only ever
/// sees host-global requests and misses every worktree-dispatched
/// agent's pending permission.
fn permission_location_directory(
    worktree_dir: Option<&str>,
    project_directory: Option<&str>,
) -> Option<String> {
    for candidate in [worktree_dir, project_directory] {
        if let Some(value) = candidate.map(str::trim).filter(|v| !v.is_empty()) {
            return Some(value.to_owned());
        }
    }
    None
}

/// Merge permission listings, deduping by request id (falling back to
/// the item's serialized form for id-less items).
fn merge_permission_requests(target: &mut Vec<Value>, incoming: Vec<Value>) {
    let mut seen: HashSet<String> = HashSet::new();
    for item in target.iter() {
        seen.insert(permission_request_key(item));
    }
    for item in incoming {
        if seen.insert(permission_request_key(&item)) {
            target.push(item);
        }
    }
}

fn permission_request_key(item: &Value) -> String {
    match permission_request_id(item) {
        Some(id) => format!("id:{id}"),
        None => format!("value:{}", serde_json::to_string(item).unwrap_or_default()),
    }
}

/// Fetch pending permission requests, optionally scoped to a location
/// directory via `x-opencode-directory` (the only scoping the host
/// honours for `/api/permission/request`; `?directory=` is ignored).
async fn fetch_permission_requests(
    state: &AppState,
    directory: Option<&str>,
) -> Result<Vec<Value>, String> {
    let upstream = state
        .oc_get_value_in_directory("/api/permission/request", directory)
        .await?;
    Ok(parse_permission_requests(&upstream))
}

/// Fallback: a session's own pending permissions via
/// `GET /api/session/{id}/permission`, which the host answers for a
/// session regardless of the caller's directory scope.
async fn fetch_session_permission_requests(
    state: &AppState,
    session_id: &str,
) -> Result<Vec<Value>, String> {
    let upstream = state
        .oc_get_value(&format!("/api/session/{session_id}/permission"))
        .await?;
    Ok(parse_permission_requests(&upstream))
}

fn parse_active_sessions(value: &Value) -> Option<HashSet<String>> {
    // Real v2 shape: {"data": {"ses_x": {...}, ...}} — ids are the object keys.
    if let Some(map) = value.get("data").and_then(Value::as_object) {
        let mut set = HashSet::new();
        for (id, entry) in map {
            if !id.is_empty() && (entry.is_object() || entry.is_string()) {
                set.insert(id.clone());
            }
        }
        return Some(set);
    }
    let items: &Vec<Value> = value
        .as_array()
        .or_else(|| value.get("data").and_then(Value::as_array))?;
    let mut set = HashSet::new();
    for item in items {
        if let Some(id) = item.as_str() {
            if !id.is_empty() {
                set.insert(id.to_owned());
            }
        } else if let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.get("sessionID").and_then(Value::as_str))
            .or_else(|| item.get("sessionId").and_then(Value::as_str))
        {
            if !id.is_empty() {
                set.insert(id.to_owned());
            }
        }
    }
    Some(set)
}

/// --- Transitive session liveness -------------------------------------
///
/// A dispatched orchestrator can spawn background subagent sessions and
/// then go idle upstream while its children keep working (the
/// subagent/task tool runs them asynchronously). The board therefore
/// cannot treat "card session left the active set" as finished while
/// any descendant work is still running. Liveness signals, any of
/// which keeps the card In Progress:
/// (a) the card session itself is in the upstream active set;
/// (b) any descendant session (session-list `parentID` chain or
///     task/subtask tool metadata links) is in the active set;
/// (c) the card session's transcript shows a pending/running tool
///     part, a latest-step `finish: "tool-calls"`, or a `step-start`
///     without a matching `step-finish` in the latest assistant item;
/// (d) an outstanding `task`/`subagent` tool call.
/// Absent/unknown status fields are never a running signal on their
/// own (fail open): only positive evidence blocks finishing, so a
/// degraded discovery fetch cannot wedge a card forever.
#[derive(Clone, Debug, Default)]
struct SessionLiveness {
    /// Descendant sessions known to still be running, sorted.
    live_children: Vec<String>,
}

fn liveness_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Child -> parent map from a session-list payload (`GET /api/session`,
/// real shape `{"data": [{id, parentID?, ...}]}`; tolerant of a bare
/// array and of `parentId`/`parent_id`/`parent` spellings).
fn session_list_parent_map(value: &Value) -> HashMap<String, String> {
    let items: Vec<&Value> = match value.as_array() {
        Some(items) => items.iter().collect(),
        None => match value.get("data") {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(Value::Object(map)) => map.values().collect(),
            _ => Vec::new(),
        },
    };
    let mut parents = HashMap::new();
    for item in items {
        let Some(id) = liveness_string(item, &["id", "sessionID", "sessionId", "session_id"])
        else {
            continue;
        };
        if let Some(parent) =
            liveness_string(item, &["parentID", "parentId", "parent_id", "parent"])
        {
            if parent != id {
                parents.insert(id, parent);
            }
        }
    }
    parents
}

fn descendants_bfs(root: &str, children_of: &HashMap<String, Vec<String>>) -> Vec<String> {
    let mut visited: HashSet<String> = HashSet::from([root.to_owned()]);
    let mut out: Vec<String> = Vec::new();
    let mut frontier: Vec<String> = vec![root.to_owned()];
    while let Some(current) = frontier.first().cloned() {
        frontier.remove(0);
        if let Some(children) = children_of.get(&current) {
            for child in children {
                if visited.insert(child.clone()) {
                    out.push(child.clone());
                    frontier.push(child.clone());
                }
            }
        }
    }
    out
}

/// The child session a tool/subtask part links to. Mirrors the
/// frontend's `sessionSubtaskChildId`: `task.ts` stores the child as
/// `state.metadata.sessionId`; direct child-id keys and the same keys
/// on part/state metadata are accepted, and the owning session itself
/// (bare `sessionID` on a part) is never reported as its own child.
fn part_child_session_id(part: &Value, owning: &str) -> Option<String> {
    let candidate = |value: Option<String>| {
        value.filter(|s| s != owning && !s.trim().is_empty())
    };
    if let Some(found) = candidate(liveness_string(
        part,
        &[
            "childSessionID",
            "childSessionId",
            "child_session_id",
            "subtaskSessionID",
            "subtaskSessionId",
            "subtask_session_id",
            "delegateSessionID",
            "delegateSessionId",
        ],
    )) {
        return Some(found);
    }
    let mut containers: Vec<&Value> = Vec::new();
    if let Some(metadata) = part.get("metadata") {
        containers.push(metadata);
    }
    if let Some(state) = part.get("state") {
        if let Some(metadata) = state.get("metadata") {
            containers.push(metadata);
        }
        containers.push(state);
    }
    for container in containers {
        if let Some(found) = candidate(liveness_string(
            container,
            &[
                "childSessionID",
                "childSessionId",
                "child_session_id",
                "sessionId",
                "sessionID",
                "session_id",
            ],
        )) {
            return Some(found);
        }
    }
    candidate(liveness_string(part, &["sessionId"]))
}

fn collect_transcript_child_sessions(value: &Value, owning: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(_) => {
            let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(kind, "tool" | "subtask") {
                if let Some(child) = part_child_session_id(value, owning) {
                    if !out.contains(&child) {
                        out.push(child);
                    }
                }
            }
            for child in value.as_object().map(|m| m.values()).into_iter().flatten() {
                collect_transcript_child_sessions(child, owning, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_transcript_child_sessions(item, owning, out);
            }
        }
        _ => {}
    }
}

/// Every descendant session id linked from a transcript's
/// task/subtask tool parts, sorted and de-duplicated.
fn transcript_child_sessions(value: &Value, owning: &str) -> Vec<String> {
    let mut out = Vec::new();
    collect_transcript_child_sessions(value, owning, &mut out);
    out.sort();
    out.dedup();
    out
}

/// Positive running-work signals inside a session transcript: returns
/// (running, outstanding child session ids from task/subagent tool
/// calls that are still pending/running). See the matrix above.
fn transcript_running_work(value: &Value, owning: &str) -> (bool, Vec<String>) {
    let mut running = false;
    let mut outstanding: Vec<String> = Vec::new();
    let items = sorted_assistant_items(value);
    for item in &items {
        for part in assistant_item_parts(item) {
            if part.get("type").and_then(Value::as_str) != Some("tool") {
                continue;
            }
            let status = part
                .get("state")
                .and_then(|state| state.get("status"))
                .and_then(Value::as_str);
            if !matches!(status, Some("pending") | Some("running")) {
                continue;
            }
            running = true;
            let tool_name = liveness_string(part, &["tool", "name"])
                .unwrap_or_default()
                .to_ascii_lowercase();
            if matches!(tool_name.as_str(), "task" | "subagent" | "task_tool") {
                if let Some(child) = part_child_session_id(part, owning) {
                    if !outstanding.contains(&child) {
                        outstanding.push(child);
                    }
                }
            }
        }
    }
    if let Some(latest) = items.last() {
        if latest.get("finish").and_then(Value::as_str) == Some("tool-calls") {
            running = true;
        }
        let mut starts = 0usize;
        let mut finishes = 0usize;
        for part in assistant_item_parts(latest) {
            match part.get("type").and_then(Value::as_str) {
                Some("step-start") => starts += 1,
                Some("step-finish") => finishes += 1,
                _ => {}
            }
        }
        if starts > finishes {
            running = true;
        }
    }
    (running, outstanding)
}

async fn fetch_session_parent_map(state: &AppState) -> HashMap<String, String> {
    match state.oc_get_value("/api/session").await {
        Ok(value) => session_list_parent_map(&value),
        Err(err) => {
            // Discovery is best-effort: a failed list fetch must never
            // break a coordinator tick (transcript links still apply).
            tracing::warn!("session list fetch for descendant discovery failed: {err}");
            HashMap::new()
        }
    }
}

/// All descendant sessions of `root`: the session-list parent chain
/// plus children linked from the root transcript's task/subtask tool
/// parts (and their descendants in the list), breadth-first.
async fn discover_descendant_sessions(
    state: &AppState,
    root: &str,
    transcript: Option<&Value>,
) -> Vec<String> {
    let parents = fetch_session_parent_map(state).await;
    let mut children_of: HashMap<String, Vec<String>> = HashMap::new();
    for (child, parent) in &parents {
        children_of.entry(parent.clone()).or_default().push(child.clone());
    }
    let transcript_owned;
    let transcript_ref = match transcript {
        Some(value) => Some(value),
        None => {
            transcript_owned = state
                .oc_get_value(&format!("/api/session/{root}/message"))
                .await
                .ok();
            transcript_owned.as_ref()
        }
    };
    if let Some(value) = transcript_ref {
        for child in transcript_child_sessions(value, root) {
            let entry = children_of.entry(root.to_owned()).or_default();
            if !entry.contains(&child) {
                entry.push(child);
            }
        }
    }
    for children in children_of.values_mut() {
        children.sort();
        children.dedup();
    }
    descendants_bfs(root, &children_of)
}

/// Full transitive liveness for a card session. `active` is the
/// upstream active-session set when known; `transcript` is reused
/// when the caller already fetched it (fetched here otherwise, also
/// best-effort). All discovery failures degrade to the signals that
/// did succeed.
async fn card_session_liveness(
    state: &AppState,
    root: &str,
    active: Option<&HashSet<String>>,
    transcript: Option<&Value>,
) -> SessionLiveness {
    let transcript_owned;
    let transcript_ref = match transcript {
        Some(value) => Some(value),
        None => {
            transcript_owned = state
                .oc_get_value(&format!("/api/session/{root}/message"))
                .await
                .ok();
            transcript_owned.as_ref()
        }
    };
    let (_, outstanding) = match transcript_ref {
        Some(value) => transcript_running_work(value, root),
        None => (false, Vec::new()),
    };
    let descendants = discover_descendant_sessions(state, root, transcript_ref).await;
    let mut live: Vec<String> = Vec::new();
    if let Some(active) = active {
        for descendant in &descendants {
            if active.contains(descendant) && !live.contains(descendant) {
                live.push(descendant.clone());
            }
        }
    }
    // An outstanding task/subagent tool call names a child that is, by
    // construction, still running even when the active set misses it.
    for child in &outstanding {
        if child != root && !live.contains(child) {
            live.push(child.clone());
        }
    }
    live.sort();
    SessionLiveness {
        live_children: live,
    }
}

/// Interrupt a session and every descendant, deepest first, so no
/// child writer is left running in a worktree the board has given up
/// on. Descendant failures are logged and swallowed; the root
/// session's own interrupt result is returned.
async fn interrupt_session_tree(state: &AppState, session_id: &str) -> Result<(), String> {
    let descendants = discover_descendant_sessions(state, session_id, None).await;
    for child in descendants.iter().rev() {
        if let Err(err) = state
            .oc_post(&format!("/api/session/{child}/interrupt"), &json!({}))
            .await
        {
            tracing::warn!("upstream interrupt failed for descendant session {child}: {err}");
        }
    }
    state
        .oc_post(&format!("/api/session/{session_id}/interrupt"), &json!({}))
        .await
        .map(|_| ())
}

/// One pending agent question. In the v2 API the `question` tool creates
/// a pending form (`GET /api/session/{id}/form`; each field carries the
/// question text in `description`, a short header in `title`, and
/// `options`). Older APIs expose question requests
/// (`GET /api/question/request`; `questions[]` carry the text in
/// `question` and a header in `header`). Both shapes parse into this.
#[derive(Clone, Debug)]
struct PendingQuestion {
    id: String,
    session_id: String,
    /// One human-readable line per field/question, options included.
    lines: Vec<String>,
}

fn pending_question_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn question_options_text(options: &Value) -> String {
    let Some(items) = options.as_array() else {
        return String::new();
    };
    let mut rendered: Vec<String> = Vec::new();
    for item in items {
        let label = if let Some(text) = item.as_str() {
            text.trim().to_owned()
        } else {
            pending_question_str(item, &["label", "value", "title", "name"])
                .unwrap_or_default()
                .to_owned()
        };
        if label.is_empty() {
            continue;
        }
        let description =
            pending_question_str(item, &["description"]).unwrap_or_default();
        if !description.is_empty() && description != label {
            rendered.push(format!("{label} — {description}"));
        } else {
            rendered.push(label);
        }
    }
    rendered.join("; ")
}

fn question_field_line(field: &Value) -> Option<String> {
    let header = pending_question_str(field, &["title", "header"]).unwrap_or_default();
    let text = pending_question_str(field, &["description", "question", "text", "prompt"])
        .unwrap_or_default();
    let mut line = if !text.is_empty() {
        text.to_owned()
    } else if !header.is_empty() {
        header.to_owned()
    } else {
        return None;
    };
    if !header.is_empty() && !text.is_empty() && header != text {
        line = format!("{header}: {text}");
    }
    if let Some(options) = field.get("options") {
        let options_text = question_options_text(options);
        if !options_text.is_empty() {
            line.push_str(&format!(" (Options: {options_text})"));
        }
    }
    Some(line)
}

/// Items of a list-shaped upstream payload: a bare array, or `data` /
/// `questions` / `forms` / `requests` arrays (`{location, data}` in v2).
fn pending_question_items(value: &Value) -> Vec<Value> {
    let items = value
        .as_array()
        .or_else(|| value.get("data").and_then(Value::as_array))
        .or_else(|| value.get("questions").and_then(Value::as_array))
        .or_else(|| value.get("forms").and_then(Value::as_array))
        .or_else(|| value.get("requests").and_then(Value::as_array));
    match items {
        Some(items) => items.clone(),
        None => Vec::new(),
    }
}

fn parse_pending_questions(value: &Value) -> Vec<PendingQuestion> {
    let mut questions = Vec::new();
    for item in pending_question_items(value) {
        if !item.is_object() {
            continue;
        }
        // Settled forms (answered/cancelled) are not pending questions.
        if let Some(status) = item
            .get("state")
            .and_then(|state| state.get("status"))
            .and_then(Value::as_str)
        {
            if status != "pending" {
                continue;
            }
        }
        let id = pending_question_str(&item, &["id", "requestID", "requestId", "formID"])
            .unwrap_or_default()
            .to_owned();
        let session_id =
            pending_question_str(&item, &["sessionID", "sessionId", "session_id"])
                .unwrap_or_default()
                .to_owned();
        let title =
            pending_question_str(&item, &["title", "header"]).unwrap_or_default().to_owned();
        let mut lines: Vec<String> = Vec::new();
        if let Some(fields) = item.get("fields").and_then(Value::as_array) {
            for field in fields {
                if let Some(line) = question_field_line(field) {
                    lines.push(line);
                }
            }
        }
        if lines.is_empty() {
            if let Some(sub) = item.get("questions").and_then(Value::as_array) {
                for field in sub {
                    if let Some(line) = question_field_line(field) {
                        lines.push(line);
                    }
                }
            }
        }
        if lines.is_empty() {
            if let Some(line) = question_field_line(&item) {
                lines.push(line);
            }
        }
        if lines.is_empty() {
            // Still pending upstream, just in a shape we cannot summarise:
            // surface its id/title rather than hide the question.
            let fallback = if !title.is_empty() {
                title.clone()
            } else if !id.is_empty() {
                format!("pending question {id}")
            } else {
                continue;
            };
            lines.push(fallback);
        }
        questions.push(PendingQuestion {
            id,
            session_id,
            lines,
        });
    }
    questions
}

/// `last_error` text for a question-blocked card.
fn pending_questions_summary(questions: &[PendingQuestion]) -> String {
    let joined = questions
        .iter()
        .flat_map(|q| q.lines.iter())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" | ");
    let mut summary: String = joined.chars().take(1000).collect();
    if joined.chars().count() > 1000 {
        summary.push('…');
    }
    format!("Agent has a question: {summary}")
}

/// Full question detail for the Coordinator outcome comment.
fn pending_questions_detail(questions: &[PendingQuestion]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for question in questions {
        for line in &question.lines {
            lines.push(format!("- {line}"));
        }
    }
    lines.join("\n")
}

/// Pending questions from the global list endpoints, split by source:
/// v2 forms (`/api/form`) and legacy question requests
/// (`/api/question/request`). Failures yield empty lists: older
/// fakes/servers may not implement either global route, and the
/// per-session endpoint below is authoritative for v2 forms.
async fn fetch_global_pending_questions(
    state: &AppState,
) -> (Vec<PendingQuestion>, Vec<PendingQuestion>) {
    let forms = match state.oc_get_value("/api/form").await {
        Ok(value) => parse_pending_questions(&value),
        Err(_) => Vec::new(),
    };
    let legacy = match state.oc_get_value("/api/question/request").await {
        Ok(value) => parse_pending_questions(&value),
        Err(_) => Vec::new(),
    };
    (forms, legacy)
}

/// Pending questions for one session. For v2 forms the per-session list
/// (`GET /api/session/{id}/form`) is authoritative when it answers —
/// unlike the global list it is not scoped to the service's default
/// location directory, and an empty answer really means "none pending"
/// (a stale global snapshot must not resurrect an answered question);
/// the global form list is only a fallback when that endpoint is
/// unavailable. Legacy global questions always merge in (a v2 server
/// has no such route, so the list is empty there).
async fn fetch_pending_questions_for_session(
    state: &AppState,
    session_id: &str,
    global_forms: &[PendingQuestion],
    global_legacy: &[PendingQuestion],
) -> Vec<PendingQuestion> {
    let mut questions: Vec<PendingQuestion> = match state
        .oc_get_value(&format!("/api/session/{session_id}/form"))
        .await
    {
        Ok(value) => parse_pending_questions(&value),
        Err(_) => global_forms
            .iter()
            .filter(|q| q.session_id == session_id)
            .cloned()
            .collect(),
    };
    for question in global_legacy
        .iter()
        .filter(|q| q.session_id == session_id)
    {
        if !questions
            .iter()
            .any(|q| !q.id.is_empty() && q.id == question.id)
        {
            questions.push(question.clone());
        }
    }
    questions
}

/// Best-effort cancellation of a session's pending forms (used when a
/// question-blocked card is retried into a fresh session, so the old
/// paused session is not left hanging on an unanswered form).
async fn cancel_pending_forms_best_effort(state: &AppState, session_id: &str) {
    if let Ok(value) = state
        .oc_get_value(&format!("/api/session/{session_id}/form"))
        .await
    {
        for question in parse_pending_questions(&value) {
            if !question.id.is_empty() {
                let _ = state
                    .oc_delete_value(&format!(
                        "/api/session/{session_id}/form/{}",
                        question.id
                    ))
                    .await;
            }
        }
    }
}

fn copy_agent_files(
    project_directory: &str,
    worktree_directory: &str,
    assigned_agent_file_path: Option<&str>,
) -> Result<(), String> {
    if let Some(source) = assigned_agent_file_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !Path::new(source).exists() {
            return Err(format!("agent file missing: {source}"));
        }
    }
    let src_dir = Path::new(project_directory)
        .join(".opencode")
        .join("agents");
    if !src_dir.exists() {
        return Ok(());
    }
    let mut files: Vec<PathBuf> = Vec::new();
    let entries = std::fs::read_dir(&src_dir)
        .map_err(|e| format!("failed to copy agent file from {}: {e}", src_dir.display()))?;
    for entry in entries {
        let entry = entry
            .map_err(|e| format!("failed to copy agent file from {}: {e}", src_dir.display()))?;
        let path = entry.path();
        let is_md = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == "md");
        if is_md && path.is_file() {
            files.push(path);
        }
    }
    if files.is_empty() {
        return Ok(());
    }
    let dest_dir = Path::new(worktree_directory)
        .join(".opencode")
        .join("agents");
    std::fs::create_dir_all(&dest_dir)
        .map_err(|e| format!("failed to copy agent file into {}: {e}", dest_dir.display()))?;
    for src in &files {
        let Some(file_name) = src.file_name() else {
            continue;
        };
        let dest = dest_dir.join(file_name);
        std::fs::copy(src, &dest)
            .map_err(|e| format!("failed to copy agent file {}: {e}", src.display()))?;
    }
    Ok(())
}

/// Check out the ticket branch in a fresh worktree for opted-in
/// projects. Idempotent when already on the branch; creates it when
/// absent, otherwise checks out the existing branch.
async fn ensure_ticket_branch(worktree: &str, branch: &str) -> Result<(), String> {
    let (ok, out) = run_git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"]).await;
    if !ok {
        return Err(format!("could not determine worktree branch: {}", out.trim()));
    }
    if out.trim() == branch {
        return Ok(());
    }
    let ref_name = format!("refs/heads/{branch}");
    let branch_exists = run_git(worktree, &["show-ref", "--verify", "--quiet", &ref_name])
        .await
        .0;
    let (ok, out) = if branch_exists {
        run_git(worktree, &["checkout", branch]).await
    } else {
        run_git(worktree, &["checkout", "-b", branch]).await
    };
    if ok {
        Ok(())
    } else {
        Err(out.trim().to_owned())
    }
}

/// Keep the last ~2000 characters of combined hook output (the tail), so a
/// failure `last_error` stays bounded while the actionable final lines —
/// including any trailing marker — survive truncation.
fn pre_worktree_output_tail(combined: &str) -> String {
    const MAX_TAIL_CHARS: usize = 2000;
    let trimmed = combined.trim();
    let char_count = trimmed.chars().count();
    if char_count <= MAX_TAIL_CHARS {
        return trimmed.to_owned();
    }
    let tail: String = trimmed.chars().skip(char_count - MAX_TAIL_CHARS).collect();
    tail.trim().to_owned()
}

/// Run the optional per-project `ticket_start.pre_worktree_command` hook in
/// the project main checkout before any worktree/session is created. Runs in
/// both worktree modes (`opencode` and `none`) and regardless of git-ness.
/// Empty/unset command is a no-op (current behaviour). On success a
/// human-facing Coordinator comment records the command; on non-zero exit,
/// spawn failure or timeout this returns `Err` (whose message carries the
/// command, exit status and truncated output tail) and the caller fails
/// dispatch into Blocked (retryable) without creating a worktree.
async fn run_pre_worktree_command(
    state: &AppState,
    card_id: &str,
    project_directory: &str,
    ticket_start: &TicketStartSettings,
) -> Result<(), String> {
    let Some(command) = ticket_start
        .pre_worktree_command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
    else {
        return Ok(());
    };

    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(project_directory)
        .kill_on_drop(true);

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(PRE_WORKTREE_COMMAND_TIMEOUT_SECS),
        cmd.output(),
    )
    .await;

    match output {
        Err(_) => Err(format!(
            "pre-worktree command timed out after {PRE_WORKTREE_COMMAND_TIMEOUT_SECS} seconds: `{command}`"
        )),
        Ok(Err(err)) => Err(format!(
            "pre-worktree command could not run: `{command}`: {err}"
        )),
        Ok(Ok(output)) => {
            // stdout then stderr, so the last printed line ends up at the
            // end of the combined text and survives tail truncation.
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            let tail = pre_worktree_output_tail(&combined);
            if output.status.success() {
                let mut body =
                    format!("Pre-worktree command succeeded: `{command}` (exit 0)");
                if !tail.is_empty() {
                    body.push_str("\n\nOutput tail:\n");
                    body.push_str(&tail);
                }
                post_landing_outcome_comment(&state.pool, card_id, &body).await;
                Ok(())
            } else if tail.is_empty() {
                Err(format!(
                    "pre-worktree command failed: `{command}` ({})",
                    output.status
                ))
            } else {
                Err(format!(
                    "pre-worktree command failed: `{command}` ({}): {tail}",
                    output.status
                ))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_to_opencode(
    state: &AppState,
    card_id: &str,
    candidate: &DispatchCandidate,
    opencode_project_id: &Option<String>,
    project_directory: &str,
    prompt: &str,
    attempts_before_increment: i64,
    ticket_start: &TicketStartSettings,
) -> Result<(String, Option<String>, Option<String>, Option<String>), String> {
    // Optional project hook: runs in the main checkout before any worktree
    // (in either worktree mode). A failure aborts dispatch here, before
    // POST /api/worktree, and the caller marks the card Blocked/retryable.
    run_pre_worktree_command(state, card_id, project_directory, ticket_start).await?;

    let mut worktree_dir: Option<String> = None;
    let mut branch: Option<String> = None;
    let project_is_git = is_git_dir(project_directory);
    let mut warning: Option<String> = None;
    let worktree_preparation_enabled = ticket_start.worktree != "none";
    let directory: String = match opencode_project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|_| project_is_git && worktree_preparation_enabled)
    {
        Some(pid) => {
            let short: String = card_id.chars().take(8).collect();
            let name = format!("task-{short}-a{attempts_before_increment}");
            let resp = state
                .oc_post("/api/worktree", &json!({ "projectID": pid, "name": name }))
                .await?;
            let dir = resp
                .get("directory")
                .and_then(Value::as_str)
                .or_else(|| resp.get("path").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "opencode worktree response missing directory".to_owned())?
                .to_owned();
            branch = resp
                .get("branch")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            worktree_dir = Some(dir.clone());
            dir
        }
        None => {
            if !project_is_git {
                warning = Some(
                    "Not a git repository: running in the project directory without a worktree"
                        .to_owned(),
                );
            } else if !worktree_preparation_enabled {
                warning = Some(
                    "Worktree preparation disabled by project settings: running in the \
                     project directory"
                        .to_owned(),
                );
            }
            project_directory.to_owned()
        }
    };

    if let Some(worktree) = worktree_dir.as_deref() {
        if ticket_start.branch_enabled() {
            let expected = ticket_start.resolve_branch(card_id);
            let (is_real_repo, _) = run_git(worktree, &["rev-parse", "--git-dir"]).await;
            if is_real_repo {
                ensure_ticket_branch(worktree, &expected).await.map_err(|err| {
                    format!(
                        "could not prepare ticket branch {expected} in worktree {worktree}: {err}"
                    )
                })?;
                branch = Some(expected);
            }
        }
        let assigned_agent_file_path: Option<String> = match candidate
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(agent_id) => match fetch_agent_row(&state.pool, agent_id).await {
                Ok(Some(agent_row)) => agent_row.get::<Option<String>, _>("file_path"),
                Ok(None) => None,
                Err(e) => return Err(format!("failed to load assigned agent file: {e}")),
            },
            None => None,
        };
        copy_agent_files(
            project_directory,
            worktree,
            assigned_agent_file_path.as_deref(),
        )?;
    }

    let session_resp = state
        .oc_post(
            "/api/session",
            &json!({ "location": { "directory": directory } }),
        )
        .await?;
    let session_id = session_resp
        .get("data")
        .and_then(|data| data.get("id"))
        .and_then(Value::as_str)
        .or_else(|| session_resp.get("id").and_then(Value::as_str))
        .or_else(|| {
            session_resp
                .get("data")
                .and_then(|data| data.get("sessionID"))
                .and_then(Value::as_str)
        })
        .or_else(|| session_resp.get("sessionID").and_then(Value::as_str))
        .or_else(|| session_resp.get("sessionId").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "opencode session response missing id".to_owned())?
        .to_owned();

    state
        .oc_post(
            &format!("/api/session/{session_id}/agent"),
            &json!({ "agent": candidate.slug }),
        )
        .await?;

    // Apply the effective model whenever one is resolved: a custom
    // agent's own model, or a model picked for the ticket itself (which
    // may be set even when the built-in agent runs, i.e. with no custom
    // `agent_id`). The coordinator substitutes the ticket pick into the
    // candidate before dispatch, so this stays a single code path.
    if let (Some(provider_id), Some(model_id)) = (
        candidate.provider_id.as_deref(),
        candidate.model_id.as_deref(),
    ) {
        if !provider_id.is_empty() && !model_id.is_empty() {
            let mut body = json!({
                "model": {
                    "id": model_id,
                    "providerID": provider_id,
                }
            });
            if let Some(variant) = candidate.variant.as_deref().filter(|v| !v.is_empty()) {
                body["model"]["variant"] = json!(variant);
            }
            state
                .oc_post(&format!("/api/session/{session_id}/model"), &body)
                .await?;
        }
    }

    state
        .oc_post(
            &format!("/api/session/{session_id}/prompt"),
            &json!({ "text": prompt }),
        )
        .await?;

    Ok((session_id, worktree_dir, branch, warning))
}

/// Stage-0 liveness (transcript part): collect every tool part in the
/// transcript that is still `running`/`pending`, together with the
/// child session it links to (when any). The card's own session being
/// out of the active set is not enough to finish while such a part
/// shows the agent still working (OPENCO-64/65 shape) — but async
/// subagent (`task`) parts are the exception that wedged cards
/// forever (OPENCO-70): the spawning part stays `running`
/// ("working in the background, you will receive a background-result
/// when it goes idle") even after the child session completes,
/// because completion is delivered as a separate message and never
/// mutates the original part. A running part that links to a child
/// session is therefore corroborated against live session state:
/// only a child still in the active set keeps it blocking, while an
/// idle/gone child makes the part stale. A running part with no child
/// link is a synchronous tool executing in the owning session itself
/// and keeps blocking (fail-safe: there is no session to corroborate
/// it against). Descendant sessions discovered from the session
/// list's `parentID` chain (OPENCO-69's enumeration, reusing its
/// shapes) are checked against the active set alongside this.
fn session_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}


/// A still-`running`/`pending` tool part and the child session it
/// links to, when it names one.
struct RunningToolPart {
    child_session_id: Option<String>,
}

fn collect_running_tool_parts(value: &Value, owning: &str, out: &mut Vec<RunningToolPart>) {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("tool") {
                let status = map
                    .get("state")
                    .and_then(|state| state.get("status"))
                    .and_then(Value::as_str);
                if matches!(status, Some("running") | Some("pending")) {
                    out.push(RunningToolPart {
                        child_session_id: part_child_session_id(value, owning),
                    });
                }
            }
            for child in map.values() {
                collect_running_tool_parts(child, owning, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_running_tool_parts(item, owning, out);
            }
        }
        _ => {}
    }
}

/// Whether a child session is positively known from the session
/// list (present as a child entry in its parent map). Unknown
/// children — only linked from transcript metadata, or the list
/// fetch failed — are not known: their running parts still block
/// fail-safe (OPENCO-69), while a known-and-idle child makes its
/// part stale (OPENCO-70/71).
fn session_list_known(list_info: &Option<SessionListInfo>, child: &str) -> bool {
    list_info
        .as_ref()
        .map(|info| info.parent_of.contains_key(child))
        .unwrap_or(false)
}

/// Whether any still-running tool part is corroborated by live
/// session state (OPENCO-70): a child-linked part blocks only while
/// its child session is active or unknown to the session list; a
/// part with no child link (a synchronous tool in the owning
/// session) always blocks.
fn transcript_has_corroborated_running_tool(
    value: &Value,
    owning: &str,
    active: &HashSet<String>,
    list_info: &Option<SessionListInfo>,
) -> bool {
    let mut parts = Vec::new();
    collect_running_tool_parts(value, owning, &mut parts);
    parts.iter().any(|part| match &part.child_session_id {
        Some(child) => active.contains(child) || !session_list_known(list_info, child),
        None => true,
    })
}

/// Whether the latest assistant item is unfinished (the OPENCO-69
/// step signal, retained alongside corroboration): it ended on
/// tool calls or has more step-starts than step-finishes.
fn transcript_has_unfinished_step(value: &Value) -> bool {
    let items = sorted_assistant_items(value);
    let Some(latest) = items.last() else {
        return false;
    };
    if latest.get("finish").and_then(Value::as_str) == Some("tool-calls") {
        return true;
    }
    let mut starts = 0usize;
    let mut finishes = 0usize;
    for part in assistant_item_parts(latest) {
        match part.get("type").and_then(Value::as_str) {
            Some("step-start") => starts += 1,
            Some("step-finish") => finishes += 1,
            _ => {}
        }
    }
    starts > finishes
}

/// Child -> parent map from a session-list
/// payload (`GET /api/session`, real shape
/// `{"data": [{id, parentID?, ...}]}`; tolerant of a bare array, a
/// `data` object keyed by session id, and `parentId`/`parent_id`/
/// `parent` spellings — the OPENCO-69 discovery shapes).
#[derive(Clone)]
struct SessionListInfo {
    parent_of: std::collections::HashMap<String, String>,
}

fn parse_session_list_info(value: &Value) -> SessionListInfo {
    let mut entries: Vec<(Option<String>, &Value)> = Vec::new();
    match value.as_array() {
        Some(items) => entries.extend(items.iter().map(|item| (None, item))),
        None => match value.get("data") {
            Some(Value::Array(items)) => {
                entries.extend(items.iter().map(|item| (None, item)))
            }
            Some(Value::Object(map)) => {
                entries.extend(map.iter().map(|(id, item)| (Some(id.clone()), item)))
            }
            _ => {}
        },
    }
    let mut parent_of = std::collections::HashMap::new();
    for (key_id, item) in entries {
        let Some(id) = session_string(item, &["id", "sessionID", "sessionId", "session_id"])
            .or(key_id)
        else {
            continue;
        };
        if let Some(parent) =
            session_string(item, &["parentID", "parentId", "parent_id", "parent"])
        {
            if parent != id {
                parent_of.insert(id, parent);
            }
        }
    }
    SessionListInfo { parent_of }
}

/// Fetch the session list for descendant discovery. Best-effort: a
/// failed fetch yields `None` (unknown) and callers fall back to the
/// transcript links and the active set alone — discovery failure must
/// never break a coordinator tick.
async fn fetch_session_list_info(state: &AppState) -> Option<SessionListInfo> {
    match state.oc_get_value("/api/session").await {
        Ok(value) => Some(parse_session_list_info(&value)),
        Err(_) => None,
    }
}

/// Per-tick memoised session list: fetched lazily on first use (only
/// ticks with an idle card session pay for it) and shared by every
/// card reconciled in the tick.
async fn cached_session_list_info(
    state: &AppState,
    cache: &mut Option<Option<SessionListInfo>>,
) -> Option<SessionListInfo> {
    if cache.is_none() {
        *cache = Some(fetch_session_list_info(state).await);
    }
    cache.as_ref().and_then(|info| info.clone())
}

/// All descendant session ids of `root`: the session-list `parentID`
/// chain plus children linked from the root transcript's
/// task/subtask parts (and their descendants in the list),
/// breadth-first, de-duplicated.
fn descendant_session_ids(
    root: &str,
    list_info: Option<&SessionListInfo>,
    transcript_children: &[String],
) -> Vec<String> {
    let mut children_of: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    if let Some(info) = list_info {
        for (child, parent) in &info.parent_of {
            children_of.entry(parent.clone()).or_default().push(child.clone());
        }
    }
    for child in transcript_children {
        let entry = children_of.entry(root.to_owned()).or_default();
        if !entry.contains(child) {
            entry.push(child.clone());
        }
    }
    let mut visited: HashSet<String> = HashSet::from([root.to_owned()]);
    let mut out: Vec<String> = Vec::new();
    let mut frontier: Vec<String> = vec![root.to_owned()];
    while let Some(current) = frontier.first().cloned() {
        frontier.remove(0);
        if let Some(children) = children_of.get(&current) {
            for child in children {
                if visited.insert(child.clone()) {
                    out.push(child.clone());
                    frontier.push(child.clone());
                }
            }
        }
    }
    out
}

/// Deterministic opt-in recovery for projects whose ticket-start settings
/// enable `auto_finalize: commit`: if HEAD is detached, attach/create the
/// configured ticket branch (preserving detached commits); if the tree is
/// dirty, stage and commit remaining work on the current branch. Returns
/// a human-readable summary of repairs (None when nothing needed repair).
/// The caller gates this on the project settings — unconfigured projects
/// get no automatic git mutations.
async fn auto_finalize_ticket_worktree(
    project_directory: &str,
    worktree_dir: &str,
    card_id: &str,
    ticket_start: &TicketStartSettings,
) -> Result<Option<String>, String> {
    let worktree = worktree_dir.trim();
    if worktree.is_empty() || project_directory.trim().is_empty() {
        return Ok(None);
    }
    let (project_real_git, _) = run_git(project_directory, &["rev-parse", "--git-dir"]).await;
    if !project_real_git && !is_git_dir(project_directory) {
        return Ok(None);
    }
    let worktree_git_entry = Path::new(worktree).join(".git").exists();
    if !worktree_git_entry && !project_real_git {
        return Ok(None);
    }

    let expected_branch = ticket_start.resolve_branch(card_id);
    let mut actions: Vec<String> = Vec::new();

    let (ok, out) = run_git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"]).await;
    if !ok {
        return Err(format!("could not determine worktree branch: {}", out.trim()));
    }
    let current = out.trim().to_owned();
    if current == "HEAD" || current.is_empty() {
        let ref_name = format!("refs/heads/{expected_branch}");
        let branch_exists = run_git(worktree, &["show-ref", "--verify", "--quiet", &ref_name])
            .await
            .0;
        let (ok, out) = if branch_exists {
            let branch_is_ancestor =
                run_git(worktree, &["merge-base", "--is-ancestor", &expected_branch, "HEAD"])
                    .await
                    .0;
            if branch_is_ancestor {
                run_git(worktree, &["checkout", "-B", &expected_branch]).await
            } else {
                run_git(worktree, &["checkout", &expected_branch]).await
            }
        } else {
            run_git(worktree, &["checkout", "-b", &expected_branch]).await
        };
        if !ok {
            return Err(format!(
                "could not attach detached HEAD to ticket branch {expected_branch}: {}",
                out.trim()
            ));
        }
        actions.push(format!(
            "attached detached HEAD to ticket branch {expected_branch}"
        ));
    }

    let (ok, branch_out) = run_git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"]).await;
    let branch = if ok && !branch_out.trim().is_empty() {
        branch_out.trim().to_owned()
    } else {
        expected_branch
    };

    let (ok, porcelain) = run_git(worktree, &["status", "--porcelain"]).await;
    if !ok {
        return Err(format!(
            "could not determine ticket worktree status: {}",
            porcelain.trim()
        ));
    }
    if !porcelain.trim().is_empty() {
        let files: Vec<String> = porcelain
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let path = line.get(3..).unwrap_or(line).trim();
                match path.rsplit_once(" -> ") {
                    Some((_, renamed)) => renamed.trim().to_owned(),
                    None => path.trim_matches('"').to_owned(),
                }
            })
            .collect();
        let (ok, out) = run_git(worktree, &["add", "-A"]).await;
        if !ok {
            return Err(format!("could not stage uncommitted work: {}", out.trim()));
        }
        let message = ticket_start.resolve_commit_message(card_id);
        let (ok, out) = run_git(worktree, &["commit", "-m", &message]).await;
        if !ok {
            return Err(format!(
                "could not auto-commit uncommitted work: {}",
                out.trim()
            ));
        }
        let (ok, hash) = run_git(worktree, &["rev-parse", "--short", "HEAD"]).await;
        let hash = if ok { hash.trim().to_owned() } else { String::new() };
        let hash_note = if hash.is_empty() {
            String::new()
        } else {
            format!(" {hash}")
        };
        actions.push(format!(
            "auto-commit{hash_note} on branch {branch} included: {}",
            files.join(", ")
        ));
    }

    if actions.is_empty() {
        Ok(None)
    } else {
        Ok(Some(actions.join("; ")))
    }
}

// ---------------------------------------------------------------------------
// Project-configurable review workflows (human / AI / hybrid)
// ---------------------------------------------------------------------------

fn opencode_session_id_from_value(value: &Value) -> Option<String> {
    value
        .get("data")
        .and_then(|data| data.get("id"))
        .and_then(Value::as_str)
        .or_else(|| value.get("id").and_then(Value::as_str))
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| data.get("sessionID"))
                .and_then(Value::as_str)
        })
        .or_else(|| value.get("sessionID").and_then(Value::as_str))
        .or_else(|| value.get("sessionId").and_then(Value::as_str))
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| data.get("sessionId"))
                .and_then(Value::as_str)
        })
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn truncate_chars_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n… (truncated)");
    out
}

fn push_unique_file(files: &mut Vec<String>, raw: &str) {
    let cleaned = raw.trim().trim_matches('"');
    if cleaned.is_empty() || cleaned == "/dev/null" {
        return;
    }
    let cleaned = cleaned
        .trim_start_matches("b/")
        .trim_start_matches("a/")
        .to_owned();
    if !files.contains(&cleaned) {
        files.push(cleaned);
    }
}

fn collect_review_diff(
    value: &Value,
    files: &mut Vec<String>,
    parts: &mut Vec<String>,
) {
    match value {
        Value::Null => {}
        Value::String(text) => {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("diff --git ") {
                    if let Some((_, right)) = rest.split_once(" b/") {
                        push_unique_file(files, right);
                    }
                } else if let Some(rest) = line.strip_prefix("+++ ") {
                    push_unique_file(files, rest);
                } else if let Some(rest) = line.strip_prefix("--- ") {
                    push_unique_file(files, rest);
                }
            }
            if !text.trim().is_empty() {
                parts.push(text.to_owned());
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_review_diff(item, files, parts);
            }
        }
        Value::Object(map) => {
            for key in [
                "file", "path", "filename", "new", "newPath", "new_path", "name",
            ] {
                if let Some(name) = map.get(key).and_then(Value::as_str) {
                    if key != "name" || map.get("diff").is_none() && map.get("patch").is_none()
                    {
                        push_unique_file(files, name);
                    } else if key == "name" {
                        push_unique_file(files, name);
                    }
                }
            }
            let mut handled = false;
            for key in ["diff", "patch", "content"] {
                if let Some(inner) = map.get(key) {
                    if !inner.is_null() {
                        handled = true;
                        collect_review_diff(inner, files, parts);
                    }
                }
            }
            if let Some(inner) = map.get("files") {
                handled = true;
                collect_review_diff(inner, files, parts);
            }
            if let Some(inner) = map.get("data") {
                if !inner.is_null() {
                    handled = true;
                    collect_review_diff(inner, files, parts);
                }
            }
            if !handled && !map.is_empty() {
                if let Ok(text) = serde_json::to_string(value) {
                    parts.push(text);
                }
            }
        }
        _ => {
            if let Ok(text) = serde_json::to_string(value) {
                parts.push(text);
            }
        }
    }
}

fn normalize_review_verdict_token(raw: &str) -> Option<&'static str> {
    let token = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '*' | '_' | '[' | ']' | '(' | ')' | '{' | '}' | '.' | ','
                    | ';' | ':' | '!'
            )
        })
        .to_ascii_lowercase()
        .replace([' ', '-'], "_");
    match token.as_str() {
        "approve" | "approved" | "approval" | "lgtm" | "pass" | "passed" | "accept"
        | "accepted" | "ok" | "ship" | "ship_it" => Some("approve"),
        "request_changes" | "requestchanges" | "request_change" | "changes_requested"
        | "changes" | "change_requested" | "revise" | "revision" | "reject" | "rejected"
        | "needs_changes" | "changes_needed" | "fix" | "fixes_needed" => {
            Some("request_changes")
        }
        "needs_human" | "need_human" | "needs_human_review" | "human" | "human_review"
        | "escalate" | "escalated" | "escalation" | "needs_review" | "uncertain"
        | "unknown" | "review" => Some("needs_human"),
        _ => None,
    }
}

fn review_key_value_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = trimmed
        .trim_start_matches(['-', '*', '#', '>', ' '])
        .trim()
        .trim_start_matches("**")
        .trim();
    let (left, right) = cleaned.split_once(':').or_else(|| cleaned.split_once('='))?;
    let key = left
        .trim()
        .trim_matches('*')
        .trim_matches('`')
        .trim_matches('"')
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_");
    let value = right
        .trim()
        .trim_start_matches("**")
        .trim()
        .trim_matches('*')
        .trim_matches('`')
        .trim_matches('"')
        .to_owned();
    if key.is_empty() {
        return None;
    }
    Some((key, value))
}

fn review_verdict_from_json(value: &Value) -> Option<(String, String)> {
    let candidates: Vec<&Value> = {
        let mut out = vec![value];
        if let Some(inner) = value.get("review") {
            out.push(inner);
        }
        if let Some(inner) = value.get("data") {
            out.push(inner);
        }
        out
    };
    for obj_value in candidates {
        let Some(obj) = obj_value.as_object() else {
            continue;
        };
        let verdict_raw = ["verdict", "review_verdict", "decision", "result", "status"]
            .iter()
            .find_map(|key| obj.get(*key).and_then(Value::as_str));
        let Some(verdict_raw) = verdict_raw else {
            continue;
        };
        let Some(verdict) = normalize_review_verdict_token(verdict_raw) else {
            continue;
        };
        let feedback = [
            "feedback",
            "reason",
            "summary",
            "comments",
            "notes",
            "details",
            "message",
            "explanation",
        ]
        .iter()
        .find_map(|key| obj.get(*key).and_then(Value::as_str))
        .unwrap_or_default()
        .trim()
        .to_owned();
        return Some((verdict.to_owned(), feedback));
    }
    None
}

/// Parse a structured AI reviewer verdict from assistant text. Tolerant of
/// JSON (`{"verdict":"approve","feedback":"..."}`), fenced JSON and the
/// default `REVIEW_VERDICT: ...` / `REVIEW_FEEDBACK: ...` lines.
fn parse_review_verdict_text(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(found) = review_verdict_from_json(&value) {
            return Some(found);
        }
    }
    // Fenced JSON / inline JSON object.
    let mut json_candidates: Vec<String> = Vec::new();
    let mut search_from = 0usize;
    while let Some(start_rel) = trimmed[search_from..].find("```") {
        let start = search_from + start_rel + 3;
        let Some(end_rel) = trimmed[start..].find("```") else {
            break;
        };
        let end = start + end_rel;
        let mut inside = trimmed[start..end].trim();
        if let Some(rest) = inside.strip_prefix("json") {
            inside = rest.trim();
        }
        if inside.starts_with('{') {
            json_candidates.push(inside.to_owned());
        }
        search_from = end + 3;
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if end > start {
            json_candidates.push(trimmed[start..=end].to_owned());
        }
    }
    for candidate in json_candidates {
        if let Ok(value) = serde_json::from_str::<Value>(&candidate) {
            if let Some(found) = review_verdict_from_json(&value) {
                return Some(found);
            }
        }
    }

    let lines: Vec<&str> = trimmed.lines().collect();
    let mut verdict: Option<String> = None;
    let mut verdict_line: Option<usize> = None;
    let mut feedback: Option<String> = None;
    for (index, line) in lines.iter().enumerate() {
        let Some((key, value)) = review_key_value_line(line) else {
            continue;
        };
        match key.as_str() {
            "review_verdict" | "verdict" | "decision" | "review_result" | "result"
            | "recommendation" => {
                if let Some(normalized) = normalize_review_verdict_token(&value) {
                    verdict = Some(normalized.to_owned());
                    verdict_line = Some(index);
                }
            }
            "review_feedback" | "feedback" | "reason" | "summary" | "comments"
            | "notes" | "details" => {
                if !value.is_empty() {
                    feedback = Some(value);
                }
            }
            _ => {}
        }
    }
    if verdict.is_none() {
        for line in lines.iter().rev() {
            let lower = line.to_ascii_lowercase();
            if !lower.contains("verdict") && !lower.contains("decision") {
                continue;
            }
            for (needle, mapped) in [
                ("needs human", "needs_human"),
                ("needs_human", "needs_human"),
                ("request changes", "request_changes"),
                ("request_changes", "request_changes"),
                ("changes requested", "request_changes"),
                ("approve", "approve"),
                ("approved", "approve"),
                ("lgtm", "approve"),
            ] {
                if lower.contains(needle) {
                    verdict = Some(mapped.to_owned());
                    verdict_line = Some(lines.iter().position(|l| *l == *line).unwrap_or(0));
                    break;
                }
            }
            if verdict.is_some() {
                break;
            }
        }
    }
    let verdict = verdict?;
    let feedback = feedback.unwrap_or_else(|| {
        if let Some(index) = verdict_line {
            let rest = lines[index + 1..].join("\n");
            let rest = rest.trim();
            if rest.is_empty() {
                trimmed.chars().take(4000).collect()
            } else {
                // Drop a leading feedback label if present.
                rest.lines()
                    .skip_while(|line| {
                        let lower = line.trim().to_ascii_lowercase();
                        lower.starts_with("review_feedback")
                            || lower.starts_with("feedback:")
                            || lower.is_empty()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_owned()
            }
        } else {
            trimmed.chars().take(4000).collect()
        }
    });
    Some((
        verdict,
        truncate_chars_text(feedback.trim(), 4000),
    ))
}

#[derive(Clone, Debug)]
struct ReviewAudit {
    agent: String,
    provider_id: Option<String>,
    model: Option<String>,
    variant: Option<String>,
    session_id: Option<String>,
}

impl ReviewAudit {
    fn model_label(&self) -> String {
        let mut label = match (&self.provider_id, &self.model) {
            (Some(provider), Some(model)) => format!("{provider}/{model}"),
            (None, Some(model)) => model.clone(),
            (Some(provider), None) => provider.clone(),
            (None, None) => return "default".to_owned(),
        };
        if let Some(variant) = self.variant.as_deref().filter(|v| !v.trim().is_empty()) {
            label.push('#');
            label.push_str(variant.trim());
        }
        label
    }
}

async fn resolve_review_audit(
    state: &AppState,
    project_id: &str,
    settings: &ReviewSettings,
) -> ReviewAudit {
    let agent = settings
        .reviewer_agent
        .clone()
        .filter(|slug| !slug.trim().is_empty())
        .unwrap_or_else(|| "build".to_owned());
    let mut provider_id = settings.reviewer_provider_id.clone();
    let mut model = settings.reviewer_model.clone();
    let mut variant = settings.reviewer_variant.clone();
    if provider_id.is_none() || model.is_none() {
        if let Ok(Some(row)) = sqlx::query(
            "SELECT provider_id, model_id, variant FROM agents \
             WHERE project_id = ? AND slug = ?",
        )
        .bind(project_id)
        .bind(&agent)
        .fetch_optional(&state.pool)
        .await
        {
            let row_provider = row
                .try_get::<Option<String>, _>("provider_id")
                .ok()
                .flatten()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let row_model = row
                .try_get::<Option<String>, _>("model_id")
                .ok()
                .flatten()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let row_variant = row
                .try_get::<Option<String>, _>("variant")
                .ok()
                .flatten()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            if provider_id.is_none() {
                provider_id = row_provider;
            }
            if model.is_none() {
                model = row_model;
            }
            if variant.is_none() {
                variant = row_variant;
            }
        }
    }
    ReviewAudit {
        agent,
        provider_id,
        model,
        variant,
        session_id: None,
    }
}

fn ai_review_comment_body(
    verdict: &str,
    feedback: &str,
    audit: &ReviewAudit,
    round: u32,
    action_note: &str,
) -> String {
    let mut body = format!(
        "AI review verdict: {verdict}\nReviewer agent: {}\nReviewer model: {}\n\
         Review session: {}\nRound: {round}",
        audit.agent,
        audit.model_label(),
        audit.session_id.as_deref().unwrap_or("none"),
    );
    if !feedback.trim().is_empty() {
        body.push_str("\n\nFeedback:\n");
        body.push_str(feedback.trim());
    }
    if !action_note.trim().is_empty() {
        body.push_str("\n\n");
        body.push_str(action_note.trim());
    }
    body
}

fn build_ai_review_prompt(
    card_id: &str,
    title: &str,
    description: &str,
    transcript_summary: &str,
    diff_files: &[String],
    diff_text: &str,
    test_context: &str,
    settings: &ReviewSettings,
) -> String {
    let verdict_instructions = "Respond with your final structured verdict in this exact format:\n\
REVIEW_VERDICT: approve | request_changes | needs_human\n\
REVIEW_FEEDBACK: <concise, actionable feedback>\n\n\
Use `approve` only when the card is complete and correct, `request_changes` for concrete \
fixes the implementer can make, and `needs_human` when human judgement is required or the \
change is ambiguous/risky.";
    let files_text = if diff_files.is_empty() {
        "none reported".to_owned()
    } else {
        diff_files.join("\n")
    };
    let context_section = if settings.context == "fresh" {
        format!(
            "Card: {card_id}\nTitle: {title}\n\nDescription:\n{}\n",
            if description.trim().is_empty() {
                "(no description)"
            } else {
                description.trim()
            }
        )
    } else {
        format!(
            "Card: {card_id}\nTitle: {title}\n\nDescription:\n{}\n\n\
Session transcript summary:\n{}\n\n\
Changed files:\n{}\n\n\
Diff:\n{}\n\n\
Test context:\n{}\n",
            if description.trim().is_empty() {
                "(no description)"
            } else {
                description.trim()
            },
            if transcript_summary.trim().is_empty() {
                "(no transcript available)"
            } else {
                transcript_summary.trim()
            },
            files_text,
            if diff_text.trim().is_empty() {
                "(no diff available)"
            } else {
                diff_text.trim()
            },
            if test_context.trim().is_empty() {
                "(no test context available)"
            } else {
                test_context.trim()
            }
        )
    };
    if let Some(template) = settings
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut rendered = template
            .replace("{{card_id}}", card_id)
            .replace("{{title}}", title)
            .replace("{{description}}", description)
            .replace("{{transcript}}", transcript_summary)
            .replace("{{diff}}", diff_text)
            .replace("{{files}}", &files_text)
            .replace("{{test_context}}", test_context)
            .replace("{{verdict_instructions}}", verdict_instructions)
            .replace("{{context}}", &context_section);
        if !template.contains("{{") {
            rendered.push_str("\n\n");
            rendered.push_str(&context_section);
        }
        if !rendered.contains("REVIEW_VERDICT") {
            rendered.push_str("\n\n");
            rendered.push_str(verdict_instructions);
        }
        return rendered;
    }
    format!(
        "You are an independent code reviewer for the OpenCode Board. Review the completed \
         card below and give a structured verdict. Do not modify files or call board mutation \
         tools; only review and report.\n\n{context_section}\n{verdict_instructions}"
    )
}

enum ReviewerRunError {
    Aborted,
    Failed(String),
}

fn transcript_has_running_tool_part(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("tool") {
                let status = map
                    .get("state")
                    .and_then(|state| state.get("status"))
                    .and_then(Value::as_str);
                if matches!(status, Some("running") | Some("pending")) {
                    return true;
                }
            }
            map.values().any(transcript_has_running_tool_part)
        }
        Value::Array(items) => items.iter().any(transcript_has_running_tool_part),
        _ => false,
    }
}

fn reviewer_reply_is_terminal(value: &Value) -> bool {
    let Some(last) = sorted_assistant_items(value).into_iter().last() else {
        return false;
    };
    if let Some(finish) = last.get("finish").and_then(Value::as_str) {
        return !matches!(finish, "tool-calls" | "tool_calls" | "tool-call");
    }
    if last
        .get("time")
        .and_then(|time| time.get("completed"))
        .is_some()
    {
        return true;
    }
    false
}

async fn run_reviewer_session(
    state: &AppState,
    card_id: &str,
    audit: &mut ReviewAudit,
    review_round: u32,
    directory: &str,
    prompt: &str,
    timeout_override_secs: Option<u64>,
) -> Result<Vec<String>, (Option<String>, ReviewerRunError)> {
    let session_resp = state
        .oc_post(
            "/api/session",
            &json!({ "location": { "directory": directory } }),
        )
        .await
        .map_err(|err| (None, ReviewerRunError::Failed(err)))?;
    let session_id = opencode_session_id_from_value(&session_resp).ok_or_else(|| {
        (
            None,
            ReviewerRunError::Failed("opencode session response missing id".to_owned()),
        )
    })?;
    audit.session_id = Some(session_id.clone());
    let now = Utc::now().to_rfc3339();
    let _ = sqlx::query(
        "UPDATE cards SET review_session_id = ?, review_agent = ?, \
         review_provider_id = ?, review_model = ?, review_variant = ?, \
         review_updated_at = ? WHERE id = ? AND review_status = 'reviewing'",
    )
    .bind(&session_id)
    .bind(&audit.agent)
    .bind(&audit.provider_id)
    .bind(&audit.model)
    .bind(&audit.variant)
    .bind(&now)
    .bind(card_id)
    .execute(&state.pool)
    .await;

    let fail = |error: String, session_id: &str| {
        (Some(session_id.to_owned()), ReviewerRunError::Failed(error))
    };
    state
        .oc_post(
            &format!("/api/session/{session_id}/agent"),
            &json!({ "agent": audit.agent }),
        )
        .await
        .map_err(|err| fail(format!("could not assign reviewer agent: {err}"), &session_id))?;
    if let (Some(provider_id), Some(model_id)) =
        (audit.provider_id.as_deref(), audit.model.as_deref())
    {
        let mut body = json!({
            "model": {
                "id": model_id,
                "providerID": provider_id,
            }
        });
        if let Some(variant) = audit.variant.as_deref().filter(|v| !v.trim().is_empty()) {
            body["model"]["variant"] = json!(variant);
        }
        state
            .oc_post(&format!("/api/session/{session_id}/model"), &body)
            .await
            .map_err(|err| fail(format!("could not assign reviewer model: {err}"), &session_id))?;
    }
    state
        .oc_post(
            &format!("/api/session/{session_id}/prompt"),
            &json!({ "text": prompt }),
        )
        .await
        .map_err(|err| fail(format!("could not prompt reviewer session: {err}"), &session_id))?;
    let _ = review_round;

    let timeout_secs = timeout_override_secs
        .unwrap_or(state.review_timeout_secs)
        .max(1);
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(timeout_secs);
    let poll_interval =
        std::time::Duration::from_millis(state.review_poll_interval_ms.max(1));
    let mut previous_reply_snapshot: Option<String> = None;
    loop {
        match sqlx::query(
            "SELECT c.review_status AS review_status, c.landing_status AS landing_status, \
             l.kind AS kind FROM cards c JOIN lists l ON l.id = c.list_id WHERE c.id = ?",
        )
        .bind(card_id)
        .fetch_optional(&state.pool)
        .await
        {
            Ok(Some(row)) => {
                let kind: String = row.get("kind");
                let status: Option<String> = row.get("review_status");
                let landing: Option<String> = row.get("landing_status");
                let landing_active = matches!(
                    landing.as_deref(),
                    Some("landing" | "landed" | "needs-input")
                );
                if kind != "review" || status.as_deref() != Some("reviewing") || landing_active
                {
                    let _ = state
                        .oc_post(
                            &format!("/api/session/{session_id}/interrupt"),
                            &json!({}),
                        )
                        .await;
                    return Err((Some(session_id), ReviewerRunError::Aborted));
                }
            }
            Ok(None) => {
                let _ = state
                    .oc_post(
                        &format!("/api/session/{session_id}/interrupt"),
                        &json!({}),
                    )
                    .await;
                return Err((Some(session_id), ReviewerRunError::Aborted));
            }
            Err(_) => {}
        }
        let now_instant = tokio::time::Instant::now();
        if now_instant >= deadline {
            let _ = state
                .oc_post(
                    &format!("/api/session/{session_id}/interrupt"),
                    &json!({}),
                )
                .await;
            return Err((
                Some(session_id),
                ReviewerRunError::Failed(format!(
                    "reviewer session timed out after {timeout_secs}s"
                )),
            ));
        }
        let remaining = deadline - now_instant;
        tokio::time::sleep(poll_interval.min(remaining)).await;
        match state
            .oc_get_value(&format!("/api/session/{session_id}/message"))
            .await
        {
            Ok(value) => {
                let texts = extract_assistant_texts(&value);
                if !texts.is_empty() {
                    let active = match state.oc_get_value("/api/session/active").await {
                        Ok(active_value) => parse_active_sessions(&active_value),
                        Err(_) => None,
                    };
                    let is_active = active
                        .as_ref()
                        .map(|set| set.contains(&session_id))
                        .unwrap_or(false);
                    if !is_active {
                        return Ok(texts);
                    }
                    let running_tool = transcript_has_running_tool_part(&value);
                    let terminal = reviewer_reply_is_terminal(&value);
                    let snapshot = texts.join("\n");
                    let stable = previous_reply_snapshot.as_deref() == Some(snapshot.as_str());
                    if !running_tool && (terminal || stable) {
                        return Ok(texts);
                    }
                    previous_reply_snapshot = Some(snapshot);
                }
            }
            Err(_err) => {}
        }
    }
}

async fn finish_ai_review_failure(
    state: &AppState,
    card_id: &str,
    project_id: &str,
    audit: &ReviewAudit,
    round: u32,
    error: &str,
    feedback_excerpt: Option<&str>,
) {
    let now = Utc::now().to_rfc3339();
    let result = sqlx::query(
        "UPDATE cards SET review_status = 'failed', review_verdict = 'needs_human', \
         review_feedback = ?, review_error = ?, review_session_id = COALESCE(?, review_session_id), \
         review_agent = ?, review_provider_id = ?, review_model = ?, review_variant = ?, \
         review_updated_at = ?, updated_at = ? \
         WHERE id = ? AND review_status = 'reviewing'",
    )
    .bind(feedback_excerpt)
    .bind(error)
    .bind(audit.session_id.as_deref())
    .bind(&audit.agent)
    .bind(&audit.provider_id)
    .bind(&audit.model)
    .bind(&audit.variant)
    .bind(&now)
    .bind(&now)
    .bind(card_id)
    .execute(&state.pool)
    .await;
    match result {
        Ok(done) if done.rows_affected() == 0 => return,
        Err(err) => {
            tracing::error!("review: failed to persist failure for card {card_id}: {err}");
            return;
        }
        _ => {}
    }
    let mut body = format!(
        "AI review failed: {error}\nReviewer agent: {}\nReviewer model: {}\n\
         Review session: {}\nRound: {round}\n\n\
         Verdict: needs_human — the card was left in Review for human review.",
        audit.agent,
        audit.model_label(),
        audit.session_id.as_deref().unwrap_or("none"),
    );
    if let Some(excerpt) = feedback_excerpt
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body.push_str("\n\nReviewer response excerpt:\n");
        body.push_str(&truncate_chars_text(excerpt, 1500));
    }
    post_outcome_comment_with_sent(&state.pool, card_id, &body, false).await;
    publish_board_changed(state, project_id, Some(card_id));
}

async fn apply_ai_review_outcome(
    state: &AppState,
    card_id: &str,
    project_id: &str,
    settings: &ReviewSettings,
    round: u32,
    audit: &ReviewAudit,
    texts: &[String],
) {
    let row = match fetch_card_row(&state.pool, card_id).await {
        Ok(Some(row)) => row,
        _ => return,
    };
    let list_id: String = row.get("list_id");
    let kind = match card_list_kind(&state.pool, &list_id).await {
        Ok(kind) => kind,
        Err(_) => return,
    };
    let status: Option<String> = row
        .try_get::<Option<String>, _>("review_status")
        .ok()
        .flatten();
    let landing_status: Option<String> = row
        .try_get::<Option<String>, _>("landing_status")
        .ok()
        .flatten();
    if kind.as_deref() != Some("review")
        || status.as_deref() != Some("reviewing")
        || matches!(
            landing_status.as_deref(),
            Some("landing" | "landed" | "needs-input")
        )
    {
        return;
    }
    let combined: String = texts
        .iter()
        .rev()
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n\n");
    let Some((verdict, feedback)) = parse_review_verdict_text(&combined) else {
        finish_ai_review_failure(
            state,
            card_id,
            project_id,
            audit,
            round,
            "reviewer response did not contain a recognised verdict (approve, request_changes or needs_human)",
            Some(&combined),
        )
        .await;
        return;
    };
    let now = Utc::now().to_rfc3339();
    match verdict.as_str() {
        "approve" => {
            let auto_land = settings.auto_starts_landing();
            let action_note = if auto_land {
                "Auto-approve is enabled: starting the normal serialized landing job (preflight, configured/discovered landing plan and test gate still apply).".to_owned()
            } else if settings.is_hybrid() {
                "Hybrid mode: AI approval is advisory — the card stays in Review for final human approval.".to_owned()
            } else {
                "auto_approve is disabled: the card stays in Review with the AI approval verdict for final human approval.".to_owned()
            };
            let updated = sqlx::query(
                "UPDATE cards SET review_status = 'approved', review_verdict = 'approve', \
                 review_feedback = ?, review_error = NULL, review_agent = ?, \
                 review_provider_id = ?, review_model = ?, review_variant = ?, \
                 review_session_id = COALESCE(?, review_session_id), \
                 review_updated_at = ?, updated_at = ? \
                 WHERE id = ? AND review_status = 'reviewing'",
            )
            .bind(&feedback)
            .bind(&audit.agent)
            .bind(&audit.provider_id)
            .bind(&audit.model)
            .bind(&audit.variant)
            .bind(audit.session_id.as_deref())
            .bind(&now)
            .bind(&now)
            .bind(card_id)
            .execute(&state.pool)
            .await;
            match updated {
                Ok(done) if done.rows_affected() == 0 => return,
                Err(err) => {
                    tracing::error!("review: failed to record approve for card {card_id}: {err}");
                    return;
                }
                _ => {}
            }
            let body = ai_review_comment_body(
                "approve",
                &feedback,
                audit,
                round,
                &action_note,
            );
            post_outcome_comment_with_sent(&state.pool, card_id, &body, false).await;
            publish_board_changed(state, project_id, Some(card_id));
            if auto_land {
                if let Err((_status, Json(err))) =
                    start_landing_for_review_card(state, card_id).await
                {
                    let message = err
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("could not start landing")
                        .to_owned();
                    let fail_now = Utc::now().to_rfc3339();
                    let _ = sqlx::query(
                        "UPDATE cards SET review_status = 'needs_human', \
                         review_error = ?, review_updated_at = ?, updated_at = ? \
                         WHERE id = ? AND review_status = 'approved'",
                    )
                    .bind(format!(
                        "AI auto-approve could not start landing: {message}"
                    ))
                    .bind(&fail_now)
                    .bind(&fail_now)
                    .bind(card_id)
                    .execute(&state.pool)
                    .await;
                    post_outcome_comment_with_sent(
                        &state.pool,
                        card_id,
                        &format!(
                            "AI auto-approve could not start the landing job: {message}. \
                             The card remains in Review for human review."
                        ),
                        false,
                    )
                    .await;
                    publish_board_changed(state, project_id, Some(card_id));
                }
            }
        }
        "request_changes" => {
            let rounds_allowed = settings.on_request_changes == "auto"
                && round <= settings.max_rounds;
            let session_id: Option<String> = row
                .try_get::<Option<String>, _>("session_id")
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty());
            if rounds_allowed {
                let send_error = if let Some(session_id) = session_id.as_deref() {
                    let _ = session_id;
                    let prompt_feedback = format!(
                        "AI reviewer requested changes (review round {round}):\n{feedback}"
                    );
                    match deliver_card_feedback(
                        state,
                        card_id,
                        project_id,
                        &row,
                        &prompt_feedback,
                        false,
                    )
                    .await
                    {
                        Ok(()) => None,
                        Err((_status, Json(err))) => Some(
                            err.get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("could not send feedback to card session")
                                .to_owned(),
                        ),
                    }
                } else {
                    Some("card has no session to send feedback to".to_owned())
                };
                if send_error.is_none() {
                    let Some(in_progress_id) =
                        list_id_for_kind(&state.pool, project_id, "in_progress")
                            .await
                            .ok()
                            .flatten()
                    else {
                        finish_ai_review_failure(
                            state,
                            card_id,
                            project_id,
                            audit,
                            round,
                            "in_progress list missing; could not return card to In Progress",
                            Some(&feedback),
                        )
                        .await;
                        return;
                    };
                    let updated = sqlx::query(
                        "UPDATE cards SET list_id = ?, session_seen_active = 0, \
                         review_status = 'request_changes', review_verdict = 'request_changes', \
                         review_feedback = ?, review_error = NULL, review_agent = ?, \
                         review_provider_id = ?, review_model = ?, review_variant = ?, \
                         review_session_id = COALESCE(?, review_session_id), \
                         review_updated_at = ?, updated_at = ? \
                         WHERE id = ? AND review_status = 'reviewing' AND list_id = ?",
                    )
                    .bind(&in_progress_id)
                    .bind(&feedback)
                    .bind(&audit.agent)
                    .bind(&audit.provider_id)
                    .bind(&audit.model)
                    .bind(&audit.variant)
                    .bind(audit.session_id.as_deref())
                    .bind(&now)
                    .bind(&now)
                    .bind(card_id)
                    .bind(&list_id)
                    .execute(&state.pool)
                    .await;
                    match updated {
                        Ok(done) if done.rows_affected() == 0 => return,
                        Err(err) => {
                            tracing::error!(
                                "review: failed to return card {card_id} to in_progress: {err}"
                            );
                            return;
                        }
                        _ => {}
                    }
                    let body = ai_review_comment_body(
                        "request_changes",
                        &feedback,
                        audit,
                        round,
                        &format!(
                            "Feedback was sent to the card session and the card returned to In Progress (review round {round} of max_rounds={}).",
                            settings.max_rounds
                        ),
                    );
                    post_outcome_comment_with_sent(&state.pool, card_id, &body, true).await;
                    publish_board_changed(state, project_id, Some(card_id));
                } else {
                    let reason = send_error.unwrap_or_default();
                    let error_text = format!(
                        "could not auto-send reviewer feedback to the card session: {reason}; \
                         leaving the card in Review for human review"
                    );
                    let updated = sqlx::query(
                        "UPDATE cards SET review_status = 'needs_human', \
                         review_verdict = 'request_changes', review_feedback = ?, \
                         review_error = ?, review_agent = ?, review_provider_id = ?, \
                         review_model = ?, review_variant = ?, \
                         review_session_id = COALESCE(?, review_session_id), \
                         review_updated_at = ?, updated_at = ? \
                         WHERE id = ? AND review_status = 'reviewing'",
                    )
                    .bind(&feedback)
                    .bind(&error_text)
                    .bind(&audit.agent)
                    .bind(&audit.provider_id)
                    .bind(&audit.model)
                    .bind(&audit.variant)
                    .bind(audit.session_id.as_deref())
                    .bind(&now)
                    .bind(&now)
                    .bind(card_id)
                    .execute(&state.pool)
                    .await;
                    match updated {
                        Ok(done) if done.rows_affected() == 0 => return,
                        Err(err) => {
                            tracing::error!(
                                "review: failed to record send failure for card {card_id}: {err}"
                            );
                            return;
                        }
                        _ => {}
                    }
                    let body = ai_review_comment_body(
                        "request_changes",
                        &feedback,
                        audit,
                        round,
                        &format!("{error_text}."),
                    );
                    post_outcome_comment_with_sent(&state.pool, card_id, &body, false).await;
                    publish_board_changed(state, project_id, Some(card_id));
                }
            } else {
                let note = if settings.on_request_changes != "auto" {
                    "on_request_changes is set to human — left in Review for human decision."
                        .to_owned()
                } else {
                    format!(
                        "Review round limit reached ({round}/{}) — left in Review for human decision.",
                        settings.max_rounds
                    )
                };
                let updated = sqlx::query(
                    "UPDATE cards SET review_status = 'needs_human', \
                     review_verdict = 'request_changes', review_feedback = ?, \
                     review_error = NULL, review_agent = ?, review_provider_id = ?, \
                     review_model = ?, review_variant = ?, \
                     review_session_id = COALESCE(?, review_session_id), \
                     review_updated_at = ?, updated_at = ? \
                     WHERE id = ? AND review_status = 'reviewing'",
                )
                .bind(&feedback)
                .bind(&audit.agent)
                .bind(&audit.provider_id)
                .bind(&audit.model)
                .bind(&audit.variant)
                .bind(audit.session_id.as_deref())
                .bind(&now)
                .bind(&now)
                .bind(card_id)
                .execute(&state.pool)
                .await;
                match updated {
                    Ok(done) if done.rows_affected() == 0 => return,
                    Err(err) => {
                        tracing::error!(
                            "review: failed to record request_changes for card {card_id}: {err}"
                        );
                        return;
                    }
                    _ => {}
                }
                let body = ai_review_comment_body(
                    "request_changes",
                    &feedback,
                    audit,
                    round,
                    &note,
                );
                post_outcome_comment_with_sent(&state.pool, card_id, &body, false).await;
                publish_board_changed(state, project_id, Some(card_id));
            }
        }
        _ => {
            let updated = sqlx::query(
                "UPDATE cards SET review_status = 'needs_human', \
                 review_verdict = 'needs_human', review_feedback = ?, review_error = NULL, \
                 review_agent = ?, review_provider_id = ?, review_model = ?, \
                 review_variant = ?, review_session_id = COALESCE(?, review_session_id), \
                 review_updated_at = ?, updated_at = ? \
                 WHERE id = ? AND review_status = 'reviewing'",
            )
            .bind(&feedback)
            .bind(&audit.agent)
            .bind(&audit.provider_id)
            .bind(&audit.model)
            .bind(&audit.variant)
            .bind(audit.session_id.as_deref())
            .bind(&now)
            .bind(&now)
            .bind(card_id)
            .execute(&state.pool)
            .await;
            match updated {
                Ok(done) if done.rows_affected() == 0 => return,
                Err(err) => {
                    tracing::error!(
                        "review: failed to record needs_human for card {card_id}: {err}"
                    );
                    return;
                }
                _ => {}
            }
            let body = ai_review_comment_body(
                "needs_human",
                &feedback,
                audit,
                round,
                "The reviewer asked for human judgement — the card stays in Review with this verdict visible.",
            );
            post_outcome_comment_with_sent(&state.pool, card_id, &body, false).await;
            publish_board_changed(state, project_id, Some(card_id));
        }
    }
}

async fn run_ai_review(
    state: AppState,
    card_id: String,
    project_id: String,
    settings: ReviewSettings,
) {
    let row = match fetch_card_row(&state.pool, &card_id).await {
        Ok(Some(row)) => row,
        _ => return,
    };
    let list_id: String = row.get("list_id");
    let kind = card_list_kind(&state.pool, &list_id).await.ok().flatten();
    let status: Option<String> = row
        .try_get::<Option<String>, _>("review_status")
        .ok()
        .flatten();
    if kind.as_deref() != Some("review") || status.as_deref() != Some("reviewing") {
        return;
    }
    let title: String = row.get("title");
    let description: String = row.get("description");
    let card_session_id: Option<String> = row
        .try_get::<Option<String>, _>("session_id")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let worktree_dir: Option<String> = row
        .try_get::<Option<String>, _>("worktree_dir")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let review_rounds: i64 = row
        .try_get::<Option<i64>, _>("review_rounds")
        .ok()
        .flatten()
        .unwrap_or(1)
        .max(1);
    let review_round = review_rounds as u32;
    let project_directory: String = sqlx::query_scalar::<_, String>(
        "SELECT directory FROM projects WHERE id = ?",
    )
    .bind(&project_id)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    let review_directory = worktree_dir
        .as_ref()
        .filter(|dir| Path::new(dir.as_str()).exists())
        .cloned()
        .unwrap_or_else(|| project_directory.clone());

    let mut audit = resolve_review_audit(&state, &project_id, &settings).await;
    let mut transcript_summary = String::new();
    let mut diff_files: Vec<String> = Vec::new();
    let mut diff_text = String::new();
    let mut test_context = String::new();
    if settings.context == "transcript" {
        if let Some(session_id) = card_session_id.as_deref() {
            match state
                .oc_get_value(&format!("/api/session/{session_id}/message"))
                .await
            {
                Ok(value) => {
                    let texts = extract_assistant_texts(&value);
                    let joined = texts
                        .iter()
                        .rev()
                        .take(6)
                        .map(|text| text.trim())
                        .filter(|text| !text.is_empty())
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    transcript_summary = truncate_chars_text(&joined, 6000);
                    if transcript_summary.trim().is_empty() {
                        transcript_summary = "(card session has no assistant transcript)".to_owned();
                    }
                }
                Err(err) => {
                    transcript_summary =
                        format!("(could not load card session transcript: {err})");
                }
            }
            match state
                .oc_get_value(&format!("/api/session/{session_id}/diff"))
                .await
            {
                Ok(value) => {
                    let mut parts: Vec<String> = Vec::new();
                    collect_review_diff(&value, &mut diff_files, &mut parts);
                    diff_text = truncate_chars_text(&parts.join("\n\n"), 5000);
                }
                Err(err) => {
                    if diff_text.is_empty() {
                        diff_text = format!("(could not load session diff: {err})");
                    }
                }
            }
        }
        if diff_files.is_empty() {
            if let Some(dir) = worktree_dir.as_deref() {
                let (ok, out) = run_git(dir, &["status", "--porcelain"]).await;
                if ok {
                    for line in out.lines() {
                        let path = line.get(3..).unwrap_or(line).trim();
                        let path = path.rsplit_once(" -> ").map(|(_, p)| p).unwrap_or(path);
                        push_unique_file(&mut diff_files, path);
                    }
                }
            }
        }
        let landing_settings = fetch_project_settings(&state.pool, &project_id)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
            .landing;
        let commands = if landing_settings.test_commands.is_empty() {
            "(none configured; landing falls back to LANDING_TEST_COMMAND)".to_owned()
        } else {
            landing_settings
                .test_commands
                .iter()
                .map(|cmd| format!("- {cmd}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut recent_test_notes: Vec<String> = Vec::new();
        if let Ok(rows) = sqlx::query_scalar::<_, String>(
            "SELECT body FROM card_comments WHERE card_id = ? \
             ORDER BY created_at DESC, rowid DESC LIMIT 12",
        )
        .bind(&card_id)
        .fetch_all(&state.pool)
        .await
        {
            for body in rows {
                let lower = body.to_ascii_lowercase();
                if lower.contains("test")
                    || lower.contains("landing")
                    || lower.contains("verif")
                    || lower.contains("pass")
                    || lower.contains("fail")
                {
                    recent_test_notes.push(truncate_chars_text(body.trim(), 500));
                    if recent_test_notes.len() >= 4 {
                        break;
                    }
                }
            }
        }
        recent_test_notes.reverse();
        test_context = format!(
            "Configured landing test command(s):\n{commands}\n\nRecent test/landing notes:\n{}",
            if recent_test_notes.is_empty() {
                "(none)".to_owned()
            } else {
                recent_test_notes.join("\n---\n")
            }
        );
    }

    let prompt = build_ai_review_prompt(
        &card_id,
        &title,
        &description,
        &transcript_summary,
        &diff_files,
        &diff_text,
        &test_context,
        &settings,
    );
    let session_result = run_reviewer_session(
        &state,
        &card_id,
        &mut audit,
        review_round,
        &review_directory,
        &prompt,
        settings.timeout_secs,
    )
    .await;
    match session_result {
        Err((_session_id, ReviewerRunError::Aborted)) => {
            return;
        }
        Err((_session_id, ReviewerRunError::Failed(error))) => {
            finish_ai_review_failure(
                &state,
                &card_id,
                &project_id,
                &audit,
                review_round,
                &error,
                None,
            )
            .await;
        }
        Ok(texts) => {
            apply_ai_review_outcome(
                &state,
                &card_id,
                &project_id,
                &settings,
                review_round,
                &audit,
                &texts,
            )
            .await;
        }
    }
}

/// Claim review cards in AI/hybrid projects whose AI review has not run yet
/// and start each reviewer in a fresh background session (never blocking the
/// coordinator tick). The claim is an atomic conditional UPDATE so
/// overlapping ticks cannot double-review a card.
async fn process_pending_ai_reviews(state: &AppState) -> Result<usize, (StatusCode, Json<Value>)> {
    let rows = sqlx::query(
        "SELECT c.id AS id, c.project_id AS project_id \
         FROM cards c JOIN lists l ON l.id = c.list_id \
         WHERE l.kind = 'review' \
         AND (c.review_status IS NULL OR c.review_status = 'pending') \
         ORDER BY c.updated_at ASC, c.rowid ASC",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let mut started = 0usize;
    for row in rows {
        let card_id: String = row.get("id");
        let project_id: String = row.get("project_id");
        let settings = fetch_project_settings(&state.pool, &project_id)
            .await
            .map_err(internal_error)?
            .unwrap_or_default();
        if !settings.review.is_ai_mode() || settings.review.trigger != "review" {
            continue;
        }
        let now = Utc::now().to_rfc3339();
        let claimed = sqlx::query(
            "UPDATE cards SET review_status = 'reviewing', review_verdict = NULL, \
             review_feedback = NULL, review_error = NULL, \
             review_agent = NULL, review_provider_id = NULL, review_model = NULL, \
             review_variant = NULL, review_session_id = NULL, \
             review_rounds = review_rounds + 1, review_updated_at = ?, updated_at = ? \
             WHERE id = ? AND (review_status IS NULL OR review_status = 'pending')",
        )
        .bind(&now)
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
        if claimed.rows_affected() == 0 {
            continue;
        }
        publish_board_changed(state, &project_id, Some(&card_id));
        let review_state = state.clone();
        let review_card_id = card_id.clone();
        let review_project_id = project_id.clone();
        let review_settings = settings.review;
        tokio::spawn(async move {
            run_ai_review(
                review_state,
                review_card_id,
                review_project_id,
                review_settings,
            )
            .await;
        });
        started += 1;
    }
    Ok(started)
}

/// Clear per-generation review verdict/status when a card enters Review so
/// the project's configured review workflow runs for the new generation
/// (review_rounds stays cumulative for loop bounding/audit). Also clear the
/// in-flight marker when leaving Review so a stale reviewer result cannot
/// overwrite a human action.
async fn reset_card_review_generation(
    pool: &SqlitePool,
    card_id: &str,
    entering_review: bool,
    leaving_review: bool,
) -> Result<(), sqlx::Error> {
    if entering_review || leaving_review {
        sqlx::query(
            "UPDATE cards SET review_status = NULL, review_verdict = NULL, \
             review_feedback = NULL, review_error = NULL, review_updated_at = NULL \
             WHERE id = ?",
        )
        .bind(card_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn coordinator_tick_inner(
    state: &AppState,
) -> Result<(u64, u64, u64, u64), (StatusCode, Json<Value>)> {
    let mut dispatched: i64 = 0;
    let mut completed: i64 = 0;
    let mut failed: i64 = 0;
    let mut accepted: i64 = 0;
    let mut permission_changed = false;
    let mut affected_project_ids: HashSet<String> = HashSet::new();

    // Reconcile (fetch active sessions once; skip entirely on any failure).
    let active_set: Option<HashSet<String>> = match state.oc_get_value("/api/session/active").await
    {
        Ok(value) => parse_active_sessions(&value),
        Err(_) => None,
    };

    // (0) Agents with a pending question. The `question` tool pauses the
    // session awaiting a human reply, so the session stays "active"
    // forever and the reconcile below would never surface it — the card
    // would sit invisibly in In Progress. Move such cards (including
    // Ready-pending ones not yet accepted) to Blocked with the question
    // text visible in `last_error` and a Coordinator outcome comment.
    // The session is paused, not dead: keep `session_id` (and the card's
    // API token) so answering the question resumes the same session.
    let (global_forms, global_legacy) = fetch_global_pending_questions(state).await;
    let question_rows = sqlx::query(
        "SELECT c.id AS id, c.session_id AS session_id, \
         c.project_id AS project_id, c.agent_id AS agent_id, \
         c.agent_slug AS agent_slug, c.attempts AS attempts \
         FROM cards c JOIN lists l ON l.id = c.list_id \
         WHERE c.session_id IS NOT NULL AND c.session_id != '' \
         AND l.kind IN ('ready', 'in_progress') \
         ORDER BY c.created_at ASC, c.rowid ASC",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    for row in &question_rows {
        let card_id: String = row.get("id");
        let session_id: String = row.get("session_id");
        let project_id: String = row.get("project_id");
        let pending = fetch_pending_questions_for_session(
            state,
            &session_id,
            &global_forms,
            &global_legacy,
        )
        .await;
        if pending.is_empty() {
            continue;
        }
        let Some(blocked_id) =
            list_id_for_kind(&state.pool, &project_id, "blocked").await?
        else {
            continue;
        };
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE cards SET list_id = ?, last_error = ?, session_seen_active = 0, \
             updated_at = ? WHERE id = ?",
        )
        .bind(&blocked_id)
        .bind(pending_questions_summary(&pending))
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
        let agent_id: Option<String> = row.get("agent_id");
        let agent_slug: Option<String> = row.get("agent_slug");
        let attempts: i64 = row.get("attempts");
        let label =
            agent_label_for_card(&state.pool, &card_id, agent_id.as_deref(), agent_slug.as_deref()).await;
        post_outcome_comment(
            &state.pool,
            &card_id,
            &format!(
                "Agent {label} has a question (session {session_id}, attempt {attempts}):\n{}",
                pending_questions_detail(&pending)
            ),
        )
        .await;
        affected_project_ids.insert(project_id.clone());
        failed += 1;
    }

    if let Some(active) = active_set {
        // (a) Ready cards pending acceptance: dispatched (session_id set,
        // never seen active) but not yet accepted into in_progress.
        let pending_rows = sqlx::query(
            "SELECT c.id AS id, c.session_id AS session_id, \
             c.session_seen_active AS session_seen_active, c.project_id AS project_id, \
             c.agent_id AS agent_id, c.agent_slug AS agent_slug, c.attempts AS attempts, \
             c.dispatched_at AS dispatched_at \
             FROM cards c JOIN lists l ON l.id = c.list_id \
             WHERE l.kind = 'ready' AND c.session_id IS NOT NULL \
             AND COALESCE(c.session_seen_active, 0) = 0 \
             ORDER BY c.created_at ASC, c.rowid ASC",
        )
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;
        let mut probe_accepted_card_ids: HashSet<String> = HashSet::new();
        for row in &pending_rows {
            let card_id: String = row.get("id");
            let session_id: String = row.get("session_id");
            let project_id: String = row.get("project_id");
            let dispatched_at: Option<String> = row.get("dispatched_at");
            let now_dt = Utc::now();
            let now = now_dt.to_rfc3339();
            if active.contains(&session_id) {
                if let Some(in_progress_id) =
                    list_id_for_kind(&state.pool, &project_id, "in_progress").await?
                {
                    sqlx::query(
                        "UPDATE cards SET list_id = ?, session_seen_active = 1, \
                         updated_at = ? WHERE id = ?",
                    )
                    .bind(&in_progress_id)
                    .bind(&now)
                    .bind(&card_id)
                    .execute(&state.pool)
                    .await
                    .map_err(internal_error)?;
                    let agent_id: Option<String> = row.get("agent_id");
                    let agent_slug: Option<String> = row.get("agent_slug");
                    let attempts: i64 = row.get("attempts");
                    let label =
                        agent_label_for_card(&state.pool, &card_id, agent_id.as_deref(), agent_slug.as_deref()).await;
                    post_outcome_comment(
                        &state.pool,
                        &card_id,
                        &format!(
                            "Agent {label} accepted the card and started working (session {session_id}, attempt {attempts})."
                        ),
                    )
                    .await;
                    affected_project_ids.insert(project_id.clone());
                    accepted += 1;
                }
            } else {
                let timeout_secs = state.acceptance_timeout_secs.min(i64::MAX as u64) as i64;
                let timeout_exceeded = dispatched_at
                    .as_deref()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&Utc))
                    .map(|dispatched_dt| now_dt > dispatched_dt + Duration::seconds(timeout_secs))
                    .unwrap_or(false);
                let mut resolved_by_probe = false;
                if !timeout_exceeded {
                    // Fast-finish race: the session may have started and
                    // finished between ticks without ever being seen
                    // active. Probe its transcript before waiting for the
                    // never-started timeout.
                    if let Ok(value) = state
                        .oc_get_value(&format!("/api/session/{session_id}/message"))
                        .await
                    {
                        let assistant_count = count_assistant_messages(&value);
                        if assistant_count >= 1 {
                            let texts = extract_assistant_texts(&value);
                            if !texts.is_empty() {
                                if let Some(in_progress_id) =
                                    list_id_for_kind(&state.pool, &project_id, "in_progress")
                                        .await?
                                {
                                    sqlx::query(
                                        "UPDATE cards SET list_id = ?, session_seen_active = 1, \
                                         updated_at = ? WHERE id = ?",
                                    )
                                    .bind(&in_progress_id)
                                    .bind(&now)
                                    .bind(&card_id)
                                    .execute(&state.pool)
                                    .await
                                    .map_err(internal_error)?;
                                    let agent_id: Option<String> = row.get("agent_id");
                                    let agent_slug: Option<String> = row.get("agent_slug");
                                    let attempts: i64 = row.get("attempts");
                                    let label = agent_label_for_card(
                                        &state.pool,
                                        &card_id,
                                        agent_id.as_deref(),
                                        agent_slug.as_deref(),
                                    )
                                    .await;
                                    post_outcome_comment(
                                        &state.pool,
                                        &card_id,
                                        &format!(
                                            "Agent {label} accepted the card and started working (session {session_id}, attempt {attempts})."
                                        ),
                                    )
                                    .await;
                                    affected_project_ids.insert(project_id.clone());
                                    accepted += 1;
                                    probe_accepted_card_ids.insert(card_id.clone());
                                    resolved_by_probe = true;
                                }
                            } else if let Some(blocked_id) =
                                list_id_for_kind(&state.pool, &project_id, "blocked").await?
                            {
                                // The session produced an assistant message
                                // with no usable text: it finished without
                                // doing anything.
                                let err_msg = "agent produced no output (session ended without any assistant response)";
                                sqlx::query(
                                    "UPDATE cards SET list_id = ?, last_error = ?, \
                                     permission_pending = 0, permission_request_id = NULL, \
                                     updated_at = ? WHERE id = ?",
                                )
                                .bind(&blocked_id)
                                .bind(err_msg)
                                .bind(&now)
                                .bind(&card_id)
                                .execute(&state.pool)
                                .await
                                .map_err(internal_error)?;
                                revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
                                let agent_id: Option<String> = row.get("agent_id");
                                let agent_slug: Option<String> = row.get("agent_slug");
                                let attempts: i64 = row.get("attempts");
                                let label = agent_label_for_card(
                                    &state.pool,
                                    &card_id,
                                    agent_id.as_deref(),
                                    agent_slug.as_deref(),
                                )
                                .await;
                                post_outcome_comment(
                                    &state.pool,
                                    &card_id,
                                    &format!(
                                        "Agent {label} failed: {err_msg} (attempt {attempts})."
                                    ),
                                )
                                .await;
                                affected_project_ids.insert(project_id.clone());
                                failed += 1;
                                resolved_by_probe = true;
                            }
                        } else {
                            // Not active and no assistant output at all. A
                            // provably-dead dispatch should not sit silently
                            // pending until the full acceptance timeout:
                            // surface it as Blocked after a short grace.
                            let grace_secs =
                                state.acceptance_grace_secs.min(i64::MAX as u64) as i64;
                            let grace_exceeded = dispatched_at
                                .as_deref()
                                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                                .map(|dt| dt.with_timezone(&Utc))
                                .map(|dispatched_dt| {
                                    now_dt > dispatched_dt + Duration::seconds(grace_secs)
                                })
                                .unwrap_or(false);
                            if grace_exceeded {
                                if let Some(blocked_id) =
                                    list_id_for_kind(&state.pool, &project_id, "blocked").await?
                                {
                                    let agent_id: Option<String> = row.get("agent_id");
                                    let agent_slug: Option<String> = row.get("agent_slug");
                                    let attempts: i64 = row.get("attempts");
                                    let label = agent_label_for_card(
                                        &state.pool,
                                        &card_id,
                                        agent_id.as_deref(),
                                        agent_slug.as_deref(),
                                    )
                                    .await;
                                    let err_msg = format!(
                                        "agent {label} never started: session {session_id} is not active and produced no assistant output within the {grace_secs}s acceptance grace (attempt {attempts}); retry, interrupt or pin another agent to recover"
                                    );
                                    sqlx::query(
                                        "UPDATE cards SET list_id = ?, last_error = ?, \
                                         permission_pending = 0, permission_request_id = NULL, \
                                         updated_at = ? WHERE id = ?",
                                    )
                                    .bind(&blocked_id)
                                    .bind(&err_msg)
                                    .bind(&now)
                                    .bind(&card_id)
                                    .execute(&state.pool)
                                    .await
                                    .map_err(internal_error)?;
                                    revoke_api_tokens_for_card_best_effort(&state.pool, &card_id)
                                        .await;
                                    post_outcome_comment(
                                        &state.pool,
                                        &card_id,
                                        &format!(
                                            "Agent {label} failed to start: session {session_id} was not active and produced no assistant output within the {grace_secs}s acceptance grace (attempt {attempts}). Card is Blocked: retry it, interrupt it, or pin another agent."
                                        ),
                                    )
                                    .await;
                                    affected_project_ids.insert(project_id.clone());
                                    failed += 1;
                                }
                            }
                        }
                    }
                }
                if !resolved_by_probe && timeout_exceeded {
                    if let Some(blocked_id) =
                        list_id_for_kind(&state.pool, &project_id, "blocked").await?
                    {
                        sqlx::query(
                            "UPDATE cards SET list_id = ?, last_error = ?, \
                             permission_pending = 0, permission_request_id = NULL, \
                             updated_at = ? WHERE id = ?",
                        )
                        .bind(&blocked_id)
                        .bind("agent never started: session not active within timeout")
                        .bind(&now)
                        .bind(&card_id)
                        .execute(&state.pool)
                        .await
                        .map_err(internal_error)?;
                        revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
                        let attempts: i64 = row.get("attempts");
                        post_outcome_comment(
                            &state.pool,
                            &card_id,
                            &format!(
                                "Agent never started: session {session_id} was not active within the acceptance timeout (attempt {attempts})."
                            ),
                        )
                        .await;
                        affected_project_ids.insert(project_id.clone());
                        failed += 1;
                    }
                }
            }
        }

        let rows = sqlx::query(
            "SELECT c.id AS id, c.session_id AS session_id, \
             c.session_seen_active AS session_seen_active, c.project_id AS project_id, \
             c.agent_id AS agent_id, c.agent_slug AS agent_slug, c.attempts AS attempts, \
             c.worktree_dir AS worktree_dir, \
             COALESCE(p.directory, '') AS project_directory \
             FROM cards c JOIN lists l ON l.id = c.list_id \
             LEFT JOIN projects p ON p.id = c.project_id \
             WHERE l.kind = 'in_progress' AND c.session_id IS NOT NULL \
             ORDER BY c.created_at ASC, c.rowid ASC",
        )
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;
        // Session list for descendant discovery, fetched lazily on the
        // first idle card session and shared across this tick's cards.
        let mut session_list_cache: Option<Option<SessionListInfo>> = None;
        for row in &rows {
            let card_id: String = row.get("id");
            // Cards accepted via the transcript probe this tick finish on
            // the next tick, not in this tick's finish loop.
            if probe_accepted_card_ids.contains(&card_id) {
                continue;
            }
            let session_id: String = row.get("session_id");
            let seen: i64 = row
                .get::<Option<i64>, _>("session_seen_active")
                .unwrap_or(0);
            let project_id: String = row.get("project_id");
            let now = Utc::now().to_rfc3339();
            if active.contains(&session_id) {
                if seen == 0 {
                    sqlx::query(
                        "UPDATE cards SET session_seen_active = 1, updated_at = ? WHERE id = ?",
                    )
                    .bind(&now)
                    .bind(&card_id)
                    .execute(&state.pool)
                    .await
                    .map_err(internal_error)?;
                }
            } else {
                let agent_id: Option<String> = row.get("agent_id");
                let agent_slug: Option<String> = row.get("agent_slug");
                let attempts: i64 = row.get("attempts");
                let label =
                    agent_label_for_card(&state.pool, &card_id, agent_id.as_deref(), agent_slug.as_deref()).await;
                // Fetch the transcript first: a successful fetch with no
                // assistant output is a failure (Blocked), while a failed
                // fetch keeps the existing Review path (best-effort summary).
                let transcript_value = state
                    .oc_get_value(&format!("/api/session/{session_id}/message"))
                    .await
                    .ok();
                let transcript_texts = transcript_value
                    .as_ref()
                    .map(extract_assistant_texts);
                // Stage 0 (corroborated transitive liveness — OPENCO-69/70/71):
                // the card session leaving the active set is not enough —
                // background subagent descendants, a corroborated
                // running/pending tool part, or an unfinished step all mean
                // real work is still running. Async subagent parts stay
                // `running` in the transcript forever after their child
                // completes, so a child-linked part only blocks while its
                // child session is active or unknown to the session list;
                // a child known from the session list and idle makes the
                // part stale (OPENCO-70), and a synchronous tool part with
                // no child link always blocks. Descendant activity counts
                // toward seen-active, and the backstop below lets a
                // never-seen parent finish on descendant + git evidence.
                let list_info =
                    cached_session_list_info(state, &mut session_list_cache).await;
                let transcript_children = transcript_value
                    .as_ref()
                    .map(|value| transcript_child_sessions(value, &session_id))
                    .unwrap_or_default();
                let descendants = descendant_session_ids(
                    &session_id,
                    list_info.as_ref(),
                    &transcript_children,
                );
                // OPENCO-69's discovery (session-list parent chain +
                // transcript links, outstanding children included) is
                // the live-children source; corroboration filters out
                // children positively known idle in the session list.
                let liveness = card_session_liveness(
                    state,
                    &session_id,
                    Some(&active),
                    transcript_value.as_ref(),
                )
                .await;
                let known_live_children: Vec<String> = liveness
                    .live_children
                    .iter()
                    .filter(|child| {
                        active.contains(*child) || !session_list_known(&list_info, child)
                    })
                    .cloned()
                    .collect();
                let corroborated_running = matches!(&transcript_value, Some(value) if transcript_has_corroborated_running_tool(value, &session_id, &active, &list_info));
                let unfinished_step = matches!(&transcript_value, Some(value) if transcript_has_unfinished_step(value));
                if !known_live_children.is_empty() || corroborated_running || unfinished_step {
                    if seen == 0 && !known_live_children.is_empty() {
                        sqlx::query(
                            "UPDATE cards SET session_seen_active = 1, updated_at = ? WHERE id = ?",
                        )
                        .bind(&now)
                        .bind(&card_id)
                        .execute(&state.pool)
                        .await
                        .map_err(internal_error)?;
                    }
                    let live_json = serde_json::to_string(&known_live_children)
                        .unwrap_or_else(|_| "[]".to_owned());
                    sqlx::query(
                        "UPDATE cards SET live_child_sessions = ?, updated_at = ? WHERE id = ?",
                    )
                    .bind(&live_json)
                    .bind(&now)
                    .bind(&card_id)
                    .execute(&state.pool)
                    .await
                    .map_err(internal_error)?;
                    continue;
                }
                let worktree_dir: String = row
                    .get::<Option<String>, _>("worktree_dir")
                    .unwrap_or_default();
                let project_directory: String = row
                    .get::<Option<String>, _>("project_directory")
                    .unwrap_or_default();
                let project_settings = fetch_project_settings(&state.pool, &project_id)
                    .await
                    .map_err(internal_error)?
                    .unwrap_or_default();
                let ticket_start = project_settings.ticket_start;
                let no_output = matches!(&transcript_texts, Some(texts) if texts.is_empty());
                // Opt-in deterministic recovery: only when the project's
                // ticket-start settings enable auto_finalize: commit. It is
                // best-effort and never blocks Review — landing preflight
                // remains the place that verifies what a merge really needs.
                if !no_output && ticket_start.auto_finalize_commit() {
                    match auto_finalize_ticket_worktree(
                        &project_directory,
                        &worktree_dir,
                        &card_id,
                        &ticket_start,
                    )
                    .await
                    {
                        Ok(Some(summary)) => {
                            post_outcome_comment(
                                &state.pool,
                                &card_id,
                                &format!(
                                    "Auto-finalized ticket worktree for session {session_id}: \
                                     {summary} (attempt {attempts})."
                                ),
                            )
                            .await;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            post_outcome_comment(
                                &state.pool,
                                &card_id,
                                &format!(
                                    "Auto-finalize could not repair ticket worktree \
                                     {worktree_dir} for session {session_id}: {err} — \
                                     leaving the card in Review; fix or commit the \
                                     worktree before landing (attempt {attempts})."
                                ),
                            )
                            .await;
                        }
                    }
                }
                if seen == 0 {
                    // Backstop (OPENCO-70): the parent was never seen
                    // active in this residency (e.g. a short final turn
                    // between ticks), yet every known descendant session
                    // is idle and the transcript has output — finish
                    // instead of wedging in in_progress forever. Without
                    // known descendants or output the manual re-entry
                    // guard still applies. No git-state gate blocks Review.
                    let has_output = matches!(&transcript_texts, Some(texts) if !texts.is_empty());
                    if descendants.is_empty() || !has_output {
                        continue;
                    }
                }
                if no_output {
                    if let Some(blocked_id) =
                        list_id_for_kind(&state.pool, &project_id, "blocked").await?
                    {
                        let err_msg = "agent produced no output (session ended without any assistant response)";
                        sqlx::query(
                            "UPDATE cards SET list_id = ?, last_error = ?, \
                             session_seen_active = 0, \
                             permission_pending = 0, permission_request_id = NULL, \
                             live_child_sessions = '[]', \
                             updated_at = ? WHERE id = ?",
                        )
                        .bind(&blocked_id)
                        .bind(err_msg)
                        .bind(&now)
                        .bind(&card_id)
                        .execute(&state.pool)
                        .await
                        .map_err(internal_error)?;
                        revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
                        post_outcome_comment(
                            &state.pool,
                            &card_id,
                            &format!("Agent {label} failed: {err_msg} (attempt {attempts})."),
                        )
                        .await;
                        affected_project_ids.insert(project_id.clone());
                        failed += 1;
                    }
                } else if let Some(review_id) =
                    list_id_for_kind(&state.pool, &project_id, "review").await?
                {
                    sqlx::query(
                        "UPDATE cards SET list_id = ?, session_seen_active = 0, \
                         permission_pending = 0, \
                         permission_request_id = NULL, live_child_sessions = '[]', \
                         review_status = NULL, review_verdict = NULL, \
                         review_feedback = NULL, review_error = NULL, \
                         review_updated_at = NULL, \
                         updated_at = ? WHERE id = ?",
                    )
                        .bind(&review_id)
                        .bind(&now)
                        .bind(&card_id)
                        .execute(&state.pool)
                        .await
                        .map_err(internal_error)?;
                    let summary = match &transcript_texts {
                        Some(texts) => texts
                            .last()
                            .map(|text| text.chars().take(1000).collect::<String>())
                            .unwrap_or_default(),
                        None => String::new(),
                    };
                    let mut body = format!("Agent {label} finished the card (attempt {attempts}).");
                    if !summary.is_empty() {
                        body.push_str("\n\n");
                        body.push_str(&summary);
                    }
                    post_outcome_comment(&state.pool, &card_id, &body).await;
                    // First finished-session handoff: surface the one-time
                    // human-facing review-policy prompt (once per project).
                    maybe_surface_review_setup_prompt(state, &project_id, &card_id).await;
                    affected_project_ids.insert(project_id.clone());
                    completed += 1;
                }
            }
            // Otherwise (not active, never seen active in this residency
            // and no backstop evidence): stay in_progress.
            // `session_seen_active` is set when the session — or any
            // descendant — is actually observed active above, so a card
            // manually moved back into in_progress is not primed into a
            // finish transition on the following tick, while a card
            // whose descendants ran during the residency still finishes
            // when they (and the parent) go idle.
        }

        // Permission reconcile: group eligible cards by their session
        // location directory (worktree, else project) and fetch pending
        // requests once per distinct directory — upstream scopes
        // `/api/permission/request` by `x-opencode-directory`, so an
        // unscoped fetch misses every worktree-dispatched session. A
        // directory whose fetch fails never sets/clears that
        // directory's cards (no set/clear, no comments for them);
        // other directories still reconcile. As a fallback, a session
        // missed by its directory listing is also checked via
        // `/api/session/{id}/permission`; failures there are ignored
        // unless the directory fetch failed too, in which case the
        // card is left untouched.
        {
            let permission_rows = sqlx::query(
                "SELECT c.id AS id, c.session_id AS session_id, \
                 c.project_id AS project_id, \
                 c.permission_pending AS permission_pending, \
                 c.permission_request_id AS permission_request_id, \
                 c.worktree_dir AS worktree_dir, \
                 COALESCE(p.directory, '') AS project_directory \
                 FROM cards c JOIN lists l ON l.id = c.list_id \
                 LEFT JOIN projects p ON p.id = c.project_id \
                 WHERE c.session_id IS NOT NULL AND c.session_id != '' \
                 AND (l.kind = 'in_progress' OR l.kind = 'ready') \
                 ORDER BY c.created_at ASC, c.rowid ASC",
            )
            .fetch_all(&state.pool)
            .await
            .map_err(internal_error)?;
            let mut locations: Vec<Option<String>> = Vec::new();
            let mut row_locations: Vec<Option<String>> =
                Vec::with_capacity(permission_rows.len());
            for row in &permission_rows {
                let project_directory: String = row.get("project_directory");
                let location = permission_location_directory(
                    row.get::<Option<String>, _>("worktree_dir").as_deref(),
                    Some(project_directory.as_str()),
                );
                if !locations.contains(&location) {
                    locations.push(location.clone());
                }
                row_locations.push(location);
            }
            let mut requests: Vec<Value> = Vec::new();
            let mut successful_locations: HashSet<Option<String>> = HashSet::new();
            for location in &locations {
                if let Ok(items) =
                    fetch_permission_requests(state, location.as_deref()).await
                {
                    merge_permission_requests(&mut requests, items);
                    successful_locations.insert(location.clone());
                }
            }
            // Per-session fallback for sessions missed by the directory
            // listings above (e.g. a session whose location moved).
            let mut session_fallback_authoritative: HashSet<String> = HashSet::new();
            let mut fallback_attempted: HashSet<String> = HashSet::new();
            for row in &permission_rows {
                let session_id: String = row.get("session_id");
                if !fallback_attempted.insert(session_id.clone()) {
                    continue;
                }
                let found = requests.iter().any(|item| {
                    permission_session_id(item) == Some(session_id.as_str())
                        && permission_request_id(item).is_some()
                });
                if found {
                    continue;
                }
                if let Ok(items) =
                    fetch_session_permission_requests(state, &session_id).await
                {
                    session_fallback_authoritative.insert(session_id.clone());
                    for mut item in items {
                        match permission_session_id(&item) {
                            Some(id) if id == session_id.as_str() => {}
                            Some(_) => continue,
                            None => {
                                if let Some(obj) = item.as_object_mut() {
                                    obj.insert(
                                        "sessionID".to_owned(),
                                        json!(session_id.clone()),
                                    );
                                }
                            }
                        }
                        merge_permission_requests(&mut requests, vec![item]);
                    }
                }
            }
            let fetched_ids: HashSet<String> = requests
                .iter()
                .filter_map(|item| permission_request_id(item).map(str::to_owned))
                .collect();
            for (row, location) in permission_rows.iter().zip(row_locations.iter()) {
                let card_id: String = row.get("id");
                let session_id: String = row.get("session_id");
                let project_id: String = row.get("project_id");
                let pending = row
                    .get::<Option<i64>, _>("permission_pending")
                    .unwrap_or(0)
                    != 0;
                let stored_id: Option<String> = row.get("permission_request_id");
                let now = Utc::now().to_rfc3339();
                let matching = requests.iter().find(|item| {
                    permission_session_id(item) == Some(session_id.as_str())
                        && permission_request_id(item).is_some()
                });
                if let Some(item) = matching {
                    let request_id =
                        permission_request_id(item).unwrap_or_default().to_owned();
                    if !pending || stored_id.as_deref() != Some(request_id.as_str()) {
                        sqlx::query(
                            "UPDATE cards SET permission_pending = 1, \
                             permission_request_id = ?, updated_at = ? WHERE id = ?",
                        )
                        .bind(&request_id)
                        .bind(&now)
                        .bind(&card_id)
                        .execute(&state.pool)
                        .await
                        .map_err(internal_error)?;
                        let action = item
                            .get("action")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|action| !action.is_empty());
                        let resources = permission_resources_text(item);
                        let mut comment = format!(
                            "Session {session_id} is waiting for permission (request {request_id})"
                        );
                        if let Some(action) = action {
                            comment.push_str(&format!(": {action}"));
                        }
                        if !resources.is_empty() {
                            comment.push_str(&format!(" for {resources}"));
                        }
                        comment.push('.');
                        post_outcome_comment(&state.pool, &card_id, &comment).await;
                        affected_project_ids.insert(project_id.clone());
                        permission_changed = true;
                    }
                } else if pending {
                    let still_present = stored_id
                        .as_deref()
                        .map(|id| fetched_ids.contains(id))
                        .unwrap_or(false);
                    // Only clear when this card's directory listing (or
                    // its per-session fallback) actually succeeded:
                    // a failed fetch must never clear a pending request.
                    let authoritative = successful_locations.contains(location)
                        || session_fallback_authoritative.contains(&session_id);
                    if !still_present && authoritative {
                        sqlx::query(
                            "UPDATE cards SET permission_pending = 0, \
                             permission_request_id = NULL, updated_at = ? WHERE id = ?",
                        )
                        .bind(&now)
                        .bind(&card_id)
                        .execute(&state.pool)
                        .await
                        .map_err(internal_error)?;
                        let comment = match &stored_id {
                            Some(old) => format!(
                                "Permission request {old} is no longer pending for session {session_id}."
                            ),
                            None => format!(
                                "Permission for session {session_id} is no longer pending."
                            ),
                        };
                        post_outcome_comment(&state.pool, &card_id, &comment).await;
                        affected_project_ids.insert(project_id.clone());
                        permission_changed = true;
                    }
                }
            }
        }
    }

    // Dispatch ready cards in creation order.
    let ready_rows = sqlx::query(
        "SELECT c.id AS id FROM cards c JOIN lists l ON l.id = c.list_id \
         WHERE l.kind = 'ready' ORDER BY c.created_at ASC, c.rowid ASC",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let ready_ids: Vec<String> = ready_rows
        .iter()
        .map(|r| r.get::<String, _>("id"))
        .collect();

    for card_id in &ready_ids {
        let Some(card_row) = fetch_card_row(&state.pool, card_id)
            .await
            .map_err(internal_error)?
        else {
            continue;
        };
        let list_id: String = card_row.get("list_id");
        if card_list_kind(&state.pool, &list_id).await?.as_deref() != Some("ready") {
            continue;
        }
        // Ready cards with a session are pending acceptance; do not redispatch.
        let existing_session_id: Option<String> = card_row.get("session_id");
        if existing_session_id
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            continue;
        }
        let attempts_before_increment: i64 = card_row.get("attempts");
        // Prior attempt's worktree, for the re-dispatch safety warning
        // below: a fresh attempt worktree must not silently orphan
        // dirty/uncommitted work left behind by the previous attempt.
        let prior_worktree_dir: Option<String> = card_row
            .try_get::<Option<String>, _>("worktree_dir")
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty());
        let prior_branch: Option<String> = card_row
            .try_get::<Option<String>, _>("branch")
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty());
        let project_id: String = card_row.get("project_id");
        let title: String = card_row.get("title");
        let description: String = card_row.get("description");
        let priority: String = card_row.get("priority");
        let labels_text: String = card_row.get("labels");
        let pinned_agent_id: Option<String> = card_row.get("pinned_agent_id");
        let ticket_model = card_model_from_row(&card_row);

        // First Ready ticket in an unconfigured project: surface the
        // workflow setup prompt before dispatch (once per project; the
        // ticket continues with defaults so it is never stuck).
        maybe_surface_workflow_setup_prompt(state, &project_id, card_id).await;

        let project_row =
            sqlx::query("SELECT directory, opencode_project_id FROM projects WHERE id = ?")
                .bind(&project_id)
                .fetch_optional(&state.pool)
                .await
                .map_err(internal_error)?;
        let Some(project_row) = project_row else {
            continue;
        };
        let project_directory: String = project_row.get("directory");
        let opencode_project_id: Option<String> = project_row.get("opencode_project_id");

        // Ingest .opencode/agents/*.md first: agent files are the single
        // source of truth, so dispatch must see files created/edited
        // since the agents list was last loaded. Read-only w.r.t. files.
        let _ = sync_project_agent_files(state, &project_id, &project_directory).await;

        // Fetch project settings once so the configured default agent can
        // steer dispatch selection and ticket_start is reused for the prompt.
        let project_settings = fetch_project_settings(&state.pool, &project_id)
            .await
            .map_err(internal_error)?
            .unwrap_or_default();
        let ticket_start = project_settings.ticket_start;

        // Enabled custom agents for this project, ordered by current
        // in-progress count ASC (ties keep created_at order from the query).
        // Subagent-mode agents are not board dispatch candidates.
        let agent_rows = sqlx::query(
            "SELECT * FROM agents WHERE project_id = ? AND enabled != 0 \
             ORDER BY created_at ASC, rowid ASC",
        )
        .bind(&project_id)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?;
        let mut candidates: Vec<DispatchCandidate> = Vec::new();
        for agent_row in &agent_rows {
            let mode: String = agent_row.get("mode");
            if mode.trim().eq_ignore_ascii_case("subagent") {
                continue;
            }
            let agent_id: String = agent_row.get("id");
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM cards c JOIN lists l ON l.id = c.list_id \
                 WHERE c.agent_id = ? AND (l.kind = 'in_progress' \
                 OR (l.kind = 'ready' AND c.session_id IS NOT NULL))",
            )
            .bind(&agent_id)
            .fetch_one(&state.pool)
            .await
            .map_err(internal_error)?;
            candidates.push(DispatchCandidate {
                slug: agent_row.get("slug"),
                agent_id: Some(agent_id),
                provider_id: agent_row.get("provider_id"),
                model_id: agent_row.get("model_id"),
                variant: agent_row.get("variant"),
                max_concurrent: agent_row.get("max_concurrent"),
                in_progress_count: count,
            });
        }
        candidates.sort_by_key(|c| c.in_progress_count);

        let mut build_directly = false;
        let mut preferred_pos: Option<usize> = None;
        if let Some(pinned) = pinned_agent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if pinned.eq_ignore_ascii_case("build") {
                build_directly = true;
            } else if let Some(pos) = candidates.iter().position(|c| c.matches(pinned)) {
                preferred_pos = Some(pos);
            }
        }
        if !build_directly && preferred_pos.is_none() {
            // No usable explicit pin: resolve the project default agent
            // (unset/empty resolves to built-in build). A configured custom
            // default that is missing, disabled or subagent-only falls back
            // to built-in build rather than an arbitrary custom agent.
            let default_agent = normalize_default_agent(&ticket_start.default_agent);
            if default_agent == "build" {
                build_directly = true;
            } else if let Some(pos) = candidates.iter().position(|c| c.matches(default_agent)) {
                preferred_pos = Some(pos);
            } else {
                build_directly = true;
            }
        }

        // Built-in build is chosen directly for explicit build pins and for
        // unpinned/default-build cards (even when custom agents exist).
        // Otherwise the preferred custom candidate (explicit pin or project
        // default) moves to the front and the least-busy candidate under cap
        // is picked; if all are at cap the card stays Ready.
        let mut candidate: DispatchCandidate = if build_directly {
            DispatchCandidate {
                slug: "build".to_owned(),
                agent_id: None,
                provider_id: None,
                model_id: None,
                variant: None,
                max_concurrent: i64::MAX,
                in_progress_count: 0,
            }
        } else {
            if let Some(pos) = preferred_pos {
                let preferred = candidates.remove(pos);
                candidates.insert(0, preferred);
            }
            let Some(found) = candidates
                .iter()
                .find(|c| c.in_progress_count < c.max_concurrent)
                .cloned()
            else {
                continue;
            };
            found
        };

        // A model picked for this ticket overrides the chosen agent's
        // model (and applies even for the built-in fallback agent).
        // Agent selection itself (pinned first, then least-busy under
        // cap) is unaffected by the ticket's model pick.
        if ticket_model.is_set() {
            candidate.provider_id = ticket_model.provider_id.clone();
            candidate.model_id = ticket_model.model_id.clone();
            candidate.variant = ticket_model.variant.clone();
        }
        let mut prompt = format!("Please complete the following task.\n\nTitle: {title}\n");
        if !description.is_empty() {
            prompt.push_str(&format!("\nDescription:\n{description}\n"));
        }
        prompt.push_str(&format!("\nPriority: {priority}\nLabels: {labels_text}\n"));
        prompt.push_str(
            "\nPlease complete this task. When you are done, report completion. \
             If you are blocked, report that you are blocked and why. \
             If you need information only a human can provide, use the question tool \
             to ask it instead of guessing: your card will move to Blocked with your \
             question visible on the board until it is answered, and this session \
             will then resume.\n",
        );
        prompt.push_str(&checklist_prompt_section(card_id, &description));
        prompt.push_str(&landing_prompt_section(card_id, &ticket_start));

        let unsent = unsent_comments(&state.pool, card_id).await?;
        let unsent_ids: Vec<String> = unsent.iter().map(|c| c.id.clone()).collect();
        if !unsent.is_empty() {
            prompt.push_str(&comments_prompt_section(&unsent));
        }

        // Ephemeral per-session token for the `board` CLI, delivered in
        // the prompt itself. The session id is only known after dispatch
        // creates the session, so it is bound onto the token row below.
        let board_token = mint_api_token(
            &state.pool,
            &project_id,
            Some(card_id),
            None,
            Some(&candidate.slug),
        )
        .await
        .map_err(internal_error)?;
        // Images the board user attached to this task, with download
        // instructions; marked sent only once dispatch succeeds below.
        let (attachments_section, unsent_attachment_ids) =
            pending_attachments_prompt(state, &board_token, card_id).await?;
        prompt.push_str(&attachments_section);
        prompt.push_str(&board_cli_section(state, &board_token, card_id, &project_id));

        let attempt = dispatch_to_opencode(
            state,
            card_id,
            &candidate,
            &opencode_project_id,
            &project_directory,
            &prompt,
            attempts_before_increment,
            &ticket_start,
        )
        .await;

        let now = Utc::now().to_rfc3339();
        match attempt {
            Err(err) => {
                if let Some(blocked_id) =
                    list_id_for_kind(&state.pool, &project_id, "blocked").await?
                {
                    sqlx::query(
                        "UPDATE cards SET list_id = ?, last_error = ?, \
                         permission_pending = 0, permission_request_id = NULL, \
                         dispatch_warning = NULL, updated_at = ? WHERE id = ?",
                    )
                    .bind(&blocked_id)
                    .bind(&err)
                    .bind(&now)
                    .bind(card_id)
                    .execute(&state.pool)
                    .await
                    .map_err(internal_error)?;
                    revoke_api_tokens_for_card_best_effort(&state.pool, card_id).await;
                    post_outcome_comment(&state.pool, card_id, &format!("Dispatch failed: {err}"))
                        .await;
                }
                affected_project_ids.insert(project_id.clone());
                failed += 1;
            }
            Ok((session_id, worktree_dir, branch, warning)) => {
                // Stay in Ready pending acceptance; reconcile moves the card
                // to in_progress once its session is seen active.
                sqlx::query(
                    "UPDATE cards SET session_id = ?, agent_id = ?, \
                     agent_slug = ?, worktree_dir = COALESCE(?, worktree_dir), \
                     branch = COALESCE(?, branch), attempts = attempts + 1, \
                     dispatched_at = ?, dispatch_warning = ?, \
                     permission_pending = 0, permission_request_id = NULL, \
                     session_seen_active = 0, last_error = NULL, updated_at = ? \
                     WHERE id = ?",
                )
                .bind(&session_id)
                .bind(&candidate.agent_id)
                .bind(&candidate.slug)
                .bind(&worktree_dir)
                .bind(&branch)
                .bind(&now)
                .bind(&warning)
                .bind(&now)
                .bind(card_id)
                .execute(&state.pool)
                .await
                .map_err(internal_error)?;
                if let Err(err) =
                    bind_api_token_session(&state.pool, &board_token, &session_id).await
                {
                    tracing::error!(
                        "failed to bind api token to session {session_id} for card {card_id}: {err}"
                    );
                }
                mark_comments_sent(&state.pool, &unsent_ids).await?;
                mark_attachments_sent(&state.pool, &unsent_attachment_ids).await?;
                // Re-dispatch safety: if the previous attempt left a
                // dirty worktree behind, surface it on the card before
                // it is silently orphaned by this fresh attempt (the
                // OPENCO-66 rescue pattern). The prior worktree and its
                // branch are left untouched on disk.
                if attempts_before_increment > 0 {
                    if let (Some(prior_dir), Some(new_dir)) =
                        (prior_worktree_dir.as_deref(), worktree_dir.as_deref())
                    {
                        if prior_dir != new_dir {
                            let (ok, porcelain) =
                                run_git(prior_dir, &["status", "--porcelain"]).await;
                            if ok {
                                let files: Vec<String> = porcelain
                                    .lines()
                                    .filter_map(|line| {
                                        let path = line.get(3..).unwrap_or(line).trim();
                                        let path = path
                                            .rsplit(" -> ")
                                            .next()
                                            .unwrap_or(path)
                                            .trim_matches('"');
                                        (!path.is_empty()).then(|| path.to_owned())
                                    })
                                    .collect();
                                if !files.is_empty() {
                                    let branch_note = prior_branch.as_deref().map_or_else(
                                        String::new,
                                        |branch| format!(" on branch {branch}"),
                                    );
                                    post_outcome_comment(
                                        &state.pool,
                                        card_id,
                                        &format!(
                                            "Warning: previous attempt {attempts_before_increment} \
                                             left uncommitted work in its ticket worktree {prior_dir}{branch_note} \
                                             ({}). The new attempt uses a fresh worktree ({new_dir}); \
                                             rescue the prior work from {prior_dir} (commit it there or \
                                             copy the files) — it will not be committed or landed automatically.",
                                            files.join(", ")
                                        ),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }
                affected_project_ids.insert(project_id.clone());
                dispatched += 1;
            }
        }
    }

    // Review workflows: claim cards in Review whose project configured an
    // AI/hybrid reviewer and start each reviewer in the background. The
    // default `human` mode never matches, so behaviour is unchanged.
    let _ = process_pending_ai_reviews(state).await?;

    if dispatched + completed + failed + accepted > 0 || permission_changed {
        for affected_project_id in &affected_project_ids {
            publish_board_changed(state, affected_project_id, None);
        }
    }

    // Durable coordinator turns: complete any timed-out/disconnected/
    // orphaned turn exactly once (late text + board-actions).
    reconcile_coordinator_turns(state).await;

    Ok((
        dispatched.max(0) as u64,
        completed.max(0) as u64,
        failed.max(0) as u64,
        accepted.max(0) as u64,
    ))
}

/// Spec-shaped core used by the background loop: never surfaces errors,
/// logging and returning zeroes instead so the loop cannot crash.
async fn coordinator_tick(state: &AppState) -> (u64, u64, u64, u64) {
    match coordinator_tick_inner(state).await {
        Ok(counts) => counts,
        Err(err) => {
            tracing::error!("coordinator tick failed: {err:?}");
            (0, 0, 0, 0)
        }
    }
}

async fn coordinator_tick_handler(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let (dispatched, completed, failed, accepted) = coordinator_tick(&state).await;
    Ok(Json(json!({
        "dispatched": dispatched,
        "completed": completed,
        "failed": failed,
        "accepted": accepted,
    })))
}

async fn coordinator_status(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let mut counts = serde_json::Map::new();
    for kind in ["ready", "in_progress", "blocked"] {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM cards c JOIN lists l ON l.id = c.list_id \
             WHERE l.kind = ?",
        )
        .bind(kind)
        .fetch_one(&state.pool)
        .await
        .map_err(internal_error)?;
        counts.insert(kind.to_owned(), json!(count));
    }
    Ok(Json(json!({
        "enabled": state.coordinator_enabled,
        "interval_secs": state.coordinator_interval_secs,
        "ready": counts.get("ready").cloned().unwrap_or_else(|| json!(0)),
        "in_progress": counts.get("in_progress").cloned().unwrap_or_else(|| json!(0)),
        "blocked": counts.get("blocked").cloned().unwrap_or_else(|| json!(0)),
    })))
}

async fn card_session_passthrough(
    state: &AppState,
    card_id: &str,
    suffix: &str,
    query: &str,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let session_id: Option<String> = row.get("session_id");
    let Some(session_id) = session_id.filter(|s| !s.trim().is_empty()) else {
        return Err(bad_request("no session for card"));
    };
    let path = with_query(format!("/api/session/{session_id}/{suffix}"), query);
    Ok(Json(state.oc_get(&path).await?))
}

/// Built-in slash commands the board executes itself, mirroring the
/// upstream WebUI palette actions (`command.session.compact` / `.undo` /
/// `.redo`): each maps to a dedicated upstream session endpoint rather
/// than the custom-command endpoint. `help` never leaves the board.
const CHAT_BUILTIN_SLASH_COMMANDS: [(&str, &str); 4] = [
    (
        "compact",
        "Summarize the session to reduce context size",
    ),
    ("undo", "Undo the last message"),
    ("redo", "Redo the last undone message"),
    ("help", "Explain the available slash commands"),
];

fn chat_builtin_slash_names() -> Vec<String> {
    CHAT_BUILTIN_SLASH_COMMANDS
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect()
}

fn chat_slash_help_text(custom_names: &[String]) -> String {
    let mut lines: Vec<String> = vec![
        "Available slash commands:".to_owned(),
        "  /compact — summarize the session to reduce context size".to_owned(),
        "  /undo — undo the last user message".to_owned(),
        "  /redo — redo the last undone message".to_owned(),
        "  /help — explain the available slash commands".to_owned(),
        "  /<name> [arguments] — run a custom OpenCode command".to_owned(),
    ];
    if !custom_names.is_empty() {
        let custom: Vec<String> = custom_names.iter().map(|n| format!("/{n}")).collect();
        lines.push(format!("Custom commands: {}", custom.join(", ")));
    }
    lines.join("\n")
}

/// Custom slash commands upstream advertises at `GET /api/command`
/// (`{data:[{name,description}]}` tolerant: bare arrays and
/// `{commands:[...]}` also work). Best-effort: an upstream failure yields
/// the built-ins only, so the menu/`/help` still work offline.
async fn upstream_custom_slash_commands(state: &AppState) -> Vec<Value> {
    let Ok(upstream) = state.oc_get_value("/api/command").await else {
        return Vec::new();
    };
    if let Some(array) = upstream.as_array() {
        return array.clone();
    }
    for key in ["data", "commands", "items"] {
        if let Some(array) = upstream.get(key).and_then(Value::as_array) {
            return array.clone();
        }
    }
    Vec::new()
}

/// Optional prompt `delivery` shared by both composers: `steer` (default
/// upstream behaviour — inject now) or `queue` (hold in the upstream
/// session inbox until the current turn finishes). Anything else is a
/// 400 before any upstream prompt is sent.
fn validated_delivery(
    payload: &Value,
) -> Result<Option<String>, (StatusCode, Json<Value>)> {
    match payload.get("delivery") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_str() {
            Some("queue") => Ok(Some("queue".to_owned())),
            Some("steer") => Ok(Some("steer".to_owned())),
            _ => Err(bad_request(
                "delivery must be \"queue\" or \"steer\"",
            )),
        },
    }
}

fn last_user_message_id(messages: &Value) -> Option<String> {
    let items: &[Value] = if let Some(array) = messages.as_array() {
        array
    } else if let Some(array) = messages.get("data").and_then(Value::as_array) {
        array
    } else if let Some(array) = messages.get("messages").and_then(Value::as_array) {
        array
    } else {
        messages.get("items").and_then(Value::as_array)?
    };
    items.iter().rev().find_map(|item| {
        let kind = item
            .get("type")
            .or_else(|| item.get("role"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase();
        if kind != "user" {
            return None;
        }
        ["id", "messageID", "message_id"]
            .iter()
            .find_map(|key| item.get(*key).and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    })
}

/// Execute one slash command against an upstream session. Built-ins map
/// to their upstream endpoints (`compact`, revert stage+commit for
/// `undo`, clear revert for `redo`); custom names go to
/// `POST /api/session/{id}/command`. Unknown names are rejected with an
/// explanation listing what is available — never sent upstream blindly.
async fn run_chat_slash_command(
    state: &AppState,
    session_id: &str,
    name: &str,
    text: &str,
    files: &[Value],
    delivery: Option<&str>,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let name = name.trim().trim_start_matches('/').trim();
    if name.is_empty() {
        return Err(bad_request("slash command name is required"));
    }
    let custom = upstream_custom_slash_commands(state).await;
    let custom_names: Vec<String> = custom
        .iter()
        .filter_map(|c| c.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();

    if name.eq_ignore_ascii_case("help") {
        return Ok(json!({
            "status": "ok",
            "command": "help",
            "help": chat_slash_help_text(&custom_names),
        }));
    }
    if session_id.trim().is_empty() {
        return Err(bad_request("no session to run the command against"));
    }
    let card_path = format!("/api/session/{session_id}");
    if name.eq_ignore_ascii_case("compact") {
        let mut body = serde_json::Map::new();
        if let Some(delivery) = delivery {
            body.insert("delivery".to_owned(), json!(delivery));
        }
        state
            .oc_post(
                &format!("{card_path}/compact"),
                &Value::Object(body),
            )
            .await
            .map_err(bad_gateway)?;
        return Ok(json!({ "status": "ok", "command": "compact" }));
    }
    if name.eq_ignore_ascii_case("undo") {
        let messages = state
            .oc_get_value(&format!("{card_path}/message"))
            .await
            .map_err(bad_gateway)?;
        let Some(message_id) = last_user_message_id(&messages) else {
            return Err(bad_request(
                "nothing to undo: the session has no user message yet",
            ));
        };
        state
            .oc_post(
                &format!("{card_path}/revert/stage"),
                &json!({ "messageID": message_id }),
            )
            .await
            .map_err(bad_gateway)?;
        state
            .oc_post(&format!("{card_path}/revert/commit"), &json!({}))
            .await
            .map_err(bad_gateway)?;
        return Ok(json!({ "status": "ok", "command": "undo" }));
    }
    if name.eq_ignore_ascii_case("redo") {
        state
            .oc_delete_value(&format!("{card_path}/revert"))
            .await
            .map_err(bad_gateway)?;
        return Ok(json!({ "status": "ok", "command": "redo" }));
    }
    if custom_names.iter().any(|n| n == name) {
        let mut body = json!({ "name": name, "text": text });
        if !files.is_empty() {
            body["files"] = json!(files);
        }
        if let Some(delivery) = delivery {
            body["delivery"] = json!(delivery);
        }
        state
            .oc_post(&format!("{card_path}/command"), &body)
            .await
            .map_err(bad_gateway)?;
        return Ok(json!({ "status": "ok", "command": name }));
    }
    let mut available = chat_builtin_slash_names();
    available.extend(custom_names);
    let message = format!(
        "unknown slash command /{name}. Available commands: {}",
        available
            .iter()
            .map(|n| format!("/{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Err(bad_request(&message))
}

/// `GET /api/opencode/commands`: the slash menu source for both
/// composers — board built-ins merged with upstream custom commands.
async fn list_opencode_commands(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let custom = upstream_custom_slash_commands(&state).await;
    let mut commands: Vec<Value> = CHAT_BUILTIN_SLASH_COMMANDS
        .iter()
        .map(|(name, description)| {
            json!({ "name": name, "description": description, "builtin": true })
        })
        .collect();
    let builtin_names = chat_builtin_slash_names();
    for entry in &custom {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        if builtin_names.iter().any(|b| b == name) {
            continue;
        }
        commands.push(json!({
            "name": name,
            "description": entry.get("description").and_then(Value::as_str).unwrap_or_default(),
            "builtin": false,
        }));
    }
    Ok(Json(json!({ "commands": commands })))
}

#[derive(serde::Deserialize)]
struct OpencodeFilesQuery {
    q: Option<String>,
}

fn url_query_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Append an already-encoded query string to an upstream path,
/// leaving the path untouched when there is nothing to forward.
fn with_query(path: String, query: &str) -> String {
    if query.is_empty() {
        path
    } else {
        format!("{path}?{query}")
    }
}

/// Optional pagination query shared by the transcript proxy routes.
/// OpenCode's `GET /api/session/:id/message` pages newest-first by
/// default (`limit=50`) and accepts `limit` (1..=200), `order`
/// (`asc`|`desc`) and an opaque `cursor`; without forwarding them the
/// board only ever sees the newest page and silently drops older
/// history on reload.
#[derive(Debug, Default, Deserialize)]
struct TranscriptPaginationQuery {
    limit: Option<String>,
    order: Option<String>,
    cursor: Option<String>,
}

impl TranscriptPaginationQuery {
    /// Validate this request's optional params; see
    /// [`validated_transcript_page`].
    fn validated(&self) -> Result<TranscriptPage, (StatusCode, Json<Value>)> {
        validated_transcript_page(
            self.limit.as_deref(),
            self.order.as_deref(),
            self.cursor.as_deref(),
        )
    }
}

/// One validated transcript page request: only the parameters the
/// caller actually supplied (and that survived validation) are
/// forwarded upstream.
#[derive(Debug, Default)]
struct TranscriptPage {
    limit: Option<String>,
    order: Option<String>,
    cursor: Option<String>,
}

impl TranscriptPage {
    /// URL-encoded query string (`""` when nothing was supplied).
    fn query_string(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(limit) = &self.limit {
            parts.push(format!("limit={limit}"));
        }
        if let Some(order) = &self.order {
            parts.push(format!("order={order}"));
        }
        if let Some(cursor) = &self.cursor {
            parts.push(format!("cursor={}", url_query_escape(cursor)));
        }
        parts.join("&")
    }
}

/// Validate the transcript pagination params before any upstream call:
/// `limit` must parse as an integer in 1..=200, `order` must be
/// `asc`/`desc`, and `cursor` must be a non-empty opaque token of at
/// most 1024 chars without whitespace or control chars. Blank optional
/// values are treated as absent. Errors name the offending parameter.
fn validated_transcript_page(
    limit: Option<&str>,
    order: Option<&str>,
    cursor: Option<&str>,
) -> Result<TranscriptPage, (StatusCode, Json<Value>)> {
    let limit = match limit.map(str::trim).filter(|value| !value.is_empty()) {
        Some(raw) => {
            let parsed: u32 = raw
                .parse()
                .map_err(|_| bad_request("limit must be an integer between 1 and 200"))?;
            if !(1..=200).contains(&parsed) {
                return Err(bad_request("limit must be between 1 and 200"));
            }
            Some(parsed.to_string())
        }
        None => None,
    };
    let order = match order.map(str::trim).filter(|value| !value.is_empty()) {
        Some("asc") => Some("asc".to_owned()),
        Some("desc") => Some("desc".to_owned()),
        Some(_) => return Err(bad_request("order must be \"asc\" or \"desc\"")),
        None => None,
    };
    let cursor = match cursor.filter(|value| !value.trim().is_empty()) {
        Some(raw) => {
            if raw.chars().count() > 1024 {
                return Err(bad_request("cursor must be at most 1024 characters"));
            }
            if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(bad_request(
                    "cursor must not contain whitespace or control characters",
                ));
            }
            Some(raw.to_owned())
        }
        None => None,
    };
    Ok(TranscriptPage {
        limit,
        order,
        cursor,
    })
}

/// `GET /api/projects/{id}/opencode/files?q=`: @-mention file suggestions,
/// proxied to upstream `GET /api/fs/find`.
async fn project_opencode_files(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Query(query): Query<OpencodeFilesQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let q = query.q.unwrap_or_default();
    let path = format!(
        "/api/fs/find?query={}&limit=20",
        url_query_escape(q.trim())
    );
    Ok(Json(state.oc_get(&path).await?))
}

async fn get_card_messages(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Query(query): Query<TranscriptPaginationQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let page = query.validated()?;
    card_session_passthrough(&state, &card_id, "message", &page.query_string()).await
}

/// A session id that may be interpolated into an upstream OpenCode
/// path: OpenCode session ids are URL-safe tokens (`ses_…`). Reject
/// anything else (path separators, `..`, whitespace/control chars)
/// so a board user cannot steer the proxy at arbitrary upstream
/// paths through this route.
fn is_valid_child_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 200
        && session_id != "."
        && !session_id.contains("..")
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Proxy a validated child session's upstream transcript. Shared by
/// the card-scoped and standalone routes; callers validate the id
/// with `is_valid_child_session_id` first.
async fn child_session_transcript(
    state: &AppState,
    session_id: &str,
    query: &str,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let path = with_query(format!("/api/session/{session_id}/message"), query);
    Ok(Json(state.oc_get(&path).await?))
}

/// Child-session transcript for subtask navigation from a card's
/// session viewer: `GET /api/cards/{id}/sessions/{sessionID}/messages`
/// proxies the upstream `GET /api/session/{sessionID}/message`
/// unchanged. Human (cookie) auth only — the route is not in
/// `api_token_route_allowed`, so Bearer `board` CLI tokens get 403
/// before this handler runs.
async fn get_card_child_session_messages(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath((card_id, session_id)): AxumPath<(String, String)>,
    Query(query): Query<TranscriptPaginationQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !is_valid_child_session_id(&session_id) {
        return Err(bad_request("invalid session id"));
    }
    let page = query.validated()?;
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    if row.is_none() {
        return Err(not_found());
    }
    child_session_transcript(&state, &session_id, &page.query_string()).await
}

/// Standalone session transcript by bare session id (coordinator
/// subagents have no board card): `GET /api/session/{sessionID}/messages`
/// proxies the upstream `GET /api/session/{sessionID}/message`
/// unchanged. Human (cookie) auth only — not in
/// `api_token_route_allowed`, so Bearer `board` CLI tokens get 403.
async fn get_session_messages_by_id(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(session_id): AxumPath<String>,
    Query(query): Query<TranscriptPaginationQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !is_valid_child_session_id(&session_id) {
        return Err(bad_request("invalid session id"));
    }
    let page = query.validated()?;
    child_session_transcript(&state, &session_id, &page.query_string()).await
}

async fn get_card_session_diff(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    card_session_passthrough(&state, &card_id, "diff", "").await
}

async fn post_card_session_prompt(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // Optional composer attachments (chat parity 5/6): same validation as
    // coordinator chat, forwarded to the upstream prompt as `files`.
    // A files-only prompt (empty text) is allowed; neither is not.
    let prompt_files = validated_prompt_files(&payload)?;
    let delivery = validated_delivery(&payload)?;
    if text.trim().is_empty() && prompt_files.is_empty() {
        return Err(bad_request("text must not be empty"));
    }
    let project_id: String = row.get("project_id");
    let list_id: String = row.get("list_id");
    let session_id: Option<String> = row.get("session_id");
    let Some(session_id) = session_id.filter(|s| !s.trim().is_empty()) else {
        return Err(bad_request("no session for card"));
    };
    let kind = card_list_kind(&state.pool, &list_id).await?;
    if matches!(kind.as_deref(), Some("done") | Some("blocked")) {
        return Err(bad_request("session closed for card"));
    }
    // Manual session-chat prompt: send the user's text verbatim, as if
    // they were messaging the session directly in OpenCode. No board
    // context / board-CLI section is appended, pending card attachments
    // are not mentioned (they ride the next non-manual follow-up), and
    // the dispatch `board` CLI token is not rotated — rotating it here
    // would revoke the token the agent already knows without delivering
    // a replacement. Non-manual follow-ups (dispatch, request-changes,
    // send-comment-to-agent) keep the board wrapper and token rotation.
    let mut prompt_body = serde_json::Map::new();
    prompt_body.insert("text".to_owned(), json!(text));
    if !prompt_files.is_empty() {
        prompt_body.insert("files".to_owned(), json!(prompt_files));
    }
    if let Some(delivery) = delivery {
        prompt_body.insert("delivery".to_owned(), json!(delivery));
    }
    state
        .oc_post(
            &format!("/api/session/{session_id}/prompt"),
            &Value::Object(prompt_body),
        )
        .await
        .map_err(bad_gateway)?;
    if kind.as_deref() == Some("review") {
        let in_progress_id = list_id_for_kind(&state.pool, &project_id, "in_progress")
            .await?
            .ok_or_else(|| internal_error("in_progress list missing"))?;
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE cards SET list_id = ?, session_seen_active = 0, updated_at = ? WHERE id = ?",
        )
        .bind(&in_progress_id)
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    }
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(json!({ "status": "ok", "card_id": card_id })))
}

/// Slash commands for the card-session composer (WebUI parity): custom
/// commands and the `compact`/`undo`/`redo` built-ins run against the
/// card's upstream session via `run_chat_slash_command`; unknown names
/// are explained, not sent.
async fn post_card_session_command(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let files = validated_prompt_files(&payload)?;
    let delivery = validated_delivery(&payload)?;
    if name.trim().eq_ignore_ascii_case("help") {
        return Ok(Json(
            run_chat_slash_command(&state, "", &name, &text, &files, delivery.as_deref())
                .await?,
        ));
    }
    let project_id: String = row.get("project_id");
    let list_id: String = row.get("list_id");
    let session_id: Option<String> = row.get("session_id");
    let Some(session_id) = session_id.filter(|s| !s.trim().is_empty()) else {
        return Err(bad_request("no session for card"));
    };
    let kind = card_list_kind(&state.pool, &list_id).await?;
    if matches!(kind.as_deref(), Some("done") | Some("blocked")) {
        return Err(bad_request("session closed for card"));
    }
    let result = run_chat_slash_command(
        &state,
        &session_id,
        &name,
        &text,
        &files,
        delivery.as_deref(),
    )
    .await?;
    // A custom command starts agent work like a prompt does: a card in
    // Review returns to In Progress.
    let ran_custom = result["command"].as_str() == Some(name.trim().trim_start_matches('/'));
    if ran_custom && kind.as_deref() == Some("review") {
        if let Some(in_progress_id) =
            list_id_for_kind(&state.pool, &project_id, "in_progress").await?
        {
            let now = Utc::now().to_rfc3339();
            sqlx::query(
                "UPDATE cards SET list_id = ?, session_seen_active = 0, updated_at = ? WHERE id = ?",
            )
            .bind(&in_progress_id)
            .bind(&now)
            .bind(&card_id)
            .execute(&state.pool)
            .await
            .map_err(internal_error)?;
        }
    }
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(result))
}

/// Resolve a card and its upstream session for a message action
/// (fork/revert): `(card_id, project_id, session_id)`.
async fn card_message_action_target(
    state: &AppState,
    card_id: &str,
) -> Result<(String, String, String), (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let project_id: String = row.get("project_id");
    let session_id = row
        .get::<Option<String>, _>("session_id")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_request("card has no session"))?;
    Ok((card_id, project_id, session_id))
}

async fn post_card_session_revert(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let (card_id, project_id, session_id) = card_message_action_target(&state, &card_id).await?;
    let message_id = parse_message_action_id(&payload)?;
    upstream_revert_session_to_message(&state, &session_id, &message_id).await?;
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(json!({
        "status": "reverted",
        "card_id": card_id,
        "session_id": session_id,
        "message_id": message_id,
    })))
}

async fn post_card_session_fork(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let (card_id, project_id, previous_session_id) =
        card_message_action_target(&state, &card_id).await?;
    let message_id = parse_message_action_id(&payload)?;
    let (new_session_id, title) =
        upstream_fork_session_from_message(&state, &previous_session_id, &message_id).await?;
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET session_id = ?, session_seen_active = 0, updated_at = ? WHERE id = ?",
    )
    .bind(&new_session_id)
    .bind(&now)
    .bind(&card_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(json!({
        "status": "forked",
        "card_id": card_id,
        "session_id": new_session_id,
        "previous_session_id": previous_session_id,
        "title": title,
    })))
}

/// Slash commands for the coordinator composer (WebUI parity): the twin
/// of `post_card_session_command`, resolved against the project's active
/// coordinator session (created upstream on first use, like the first
/// coordinator prompt).
async fn post_coordinator_command(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let project_row = sqlx::query("SELECT id, name, directory FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?;
    let Some(project_row) = project_row else {
        return Err(not_found());
    };
    let directory: String = project_row.get("directory");
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let files = validated_prompt_files(&payload)?;
    let delivery = validated_delivery(&payload)?;
    if name.trim().eq_ignore_ascii_case("help") {
        return Ok(Json(
            run_chat_slash_command(&state, "", &name, &text, &files, delivery.as_deref())
                .await?,
        ));
    }
    let local_session = ensure_active_coordinator_session(&state, &project_id).await?;
    let local_session_id = local_session.id.clone();
    let session_id = match local_session.session_id {
        Some(existing) => existing,
        None => {
            let desired_agent = sqlx::query_scalar::<_, Option<String>>(
                "SELECT agent_slug FROM coordinator_sessions WHERE project_id = ?",
            )
            .bind(&project_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal_error)?
            .flatten()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "build".to_owned());
            let resp = state
                .oc_post(
                    "/api/session",
                    &json!({ "location": { "directory": directory } }),
                )
                .await
                .map_err(bad_gateway)?;
            let new_session_id = resp
                .get("data")
                .and_then(|data| data.get("id"))
                .and_then(Value::as_str)
                .or_else(|| resp.get("id").and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| bad_gateway("opencode session response missing id".to_owned()))?
                .to_owned();
            state
                .oc_post(
                    &format!("/api/session/{new_session_id}/agent"),
                    &json!({ "agent": desired_agent.as_str() }),
                )
                .await
                .map_err(bad_gateway)?;
            let now = Utc::now().to_rfc3339();
            sqlx::query(
                "UPDATE coordinator_chat_sessions SET session_id = ?, updated_at = ? \
                 WHERE project_id = ? AND id = ?",
            )
            .bind(&new_session_id)
            .bind(&now)
            .bind(&project_id)
            .bind(&local_session_id)
            .execute(&state.pool)
            .await
            .map_err(internal_error)?;
            sync_coordinator_active_pointer(&state, &project_id, Some(&new_session_id)).await?;
            new_session_id
        }
    };
    let result = run_chat_slash_command(
        &state,
        &session_id,
        &name,
        &text,
        &files,
        delivery.as_deref(),
    )
    .await?;
    // Record the command invocation in the local transcript like a
    // normal coordinator message, now that it succeeded upstream.
    let label = format!("/{}", name.trim().trim_start_matches('/'));
    let body = if text.trim().is_empty() {
        label
    } else {
        format!("{label} {}", text.trim())
    };
    let user_message_id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO chat_messages \
         (id, project_id, coordinator_session_id, role, author_id, author_name, body, actions_json, created_at) \
         VALUES (?, ?, ?, 'user', ?, ?, ?, '[]', ?)",
    )
    .bind(&user_message_id)
    .bind(&project_id)
    .bind(&local_session_id)
    .bind(&user.id)
    .bind(&user.name)
    .bind(&body)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    publish_board_changed(&state, &project_id, None);
    Ok(Json(result))
}

/// Composer Stop (chat parity 5/6): interrupt the card's upstream session
/// WITHOUT closing the card — unlike drawer Interrupt (`interrupt_card`),
/// which clears the session and returns the card to Ready. Stop just halts
/// the current run so the user can send a follow-up in the same session,
/// mirroring `interrupt_coordinator_chat`.
async fn interrupt_card_session(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let project_id: String = row.get("project_id");
    let session_id: Option<String> = row.get("session_id");
    let Some(session_id) = session_id.filter(|s| !s.trim().is_empty()) else {
        return Err(bad_request("no session for card"));
    };
    // Stop halts the whole session tree: descendant subagent sessions
    // are interrupted first (best-effort), then the card session
    // itself, whose failure still surfaces as a bad gateway.
    interrupt_session_tree(&state, &session_id)
        .await
        .map_err(bad_gateway)?;
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(json!({ "status": "interrupted", "card_id": card_id })))
}

/// A task title + Markdown description generated from a session.
struct GeneratedTask {
    title: String,
    description: String,
    priority: Option<String>,
    labels: Option<Value>,
}

fn clean_generated_title(raw: &str) -> String {
    let mut title = raw.trim().to_owned();
    // Strip a leading Markdown heading marker / bullet / bold markers.
    title = title.trim_start_matches('#').trim().to_owned();
    if let Some(rest) = title.strip_prefix("- ").or_else(|| title.strip_prefix("* ")) {
        title = rest.trim().to_owned();
    }
    if let Some(rest) = title.strip_prefix("**").and_then(|s| s.strip_suffix("**")) {
        title = rest.trim().to_owned();
    }
    title.trim_matches('"').trim().to_owned()
}

fn generated_task_from_json_value(value: &Value) -> Option<GeneratedTask> {
    let title = payload_string_field(
        value,
        &["title", "task_title", "headline", "name"],
    )?;
    let description = payload_string_field(
        value,
        &["description", "summary", "body", "details", "markdown", "content"],
    )
    .unwrap_or_default();
    let priority = payload_string_field(value, &["priority"]);
    let labels = value.get("labels").filter(|v| !v.is_null()).cloned();
    Some(GeneratedTask {
        title: clean_generated_title(&title),
        description,
        priority,
        labels,
    })
}

fn generated_task_text_field(value: &Value) -> Option<String> {
    // A JSON payload without a title may still carry the generated prose in
    // a text-like field; that prose is then parsed as plain/labelled text.
    if let Some(text) = payload_string_field(value, &["text", "description", "summary", "body"]) {
        return Some(text);
    }
    if let Some(data) = value.get("data") {
        return generated_task_text_field(data);
    }
    None
}

fn parse_generated_task_text(raw: &str, fallback_title: &str) -> GeneratedTask {
    let text = raw.trim();
    if text.is_empty() {
        return GeneratedTask {
            title: clean_generated_title(fallback_title),
            description: String::new(),
            priority: None,
            labels: None,
        };
    }

    // Candidates: the whole text, fenced blocks, and any embedded JSON
    // object. The session model is asked for JSON, but be tolerant of
    // models that wrap it in fences or add surrounding prose.
    let mut candidates: Vec<String> = vec![text.to_owned()];
    let mut rest = text;
    while let Some(start_rel) = rest.find("```") {
        let after = &rest[start_rel + 3..];
        if let Some(end_rel) = after.find("```") {
            let block = &after[..end_rel];
            let block = block
                .strip_prefix(|c: char| c.is_ascii_alphabetic())
                .unwrap_or(block);
            let block = block.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
            if !block.trim().is_empty() {
                candidates.push(block.trim().to_owned());
            }
            rest = &after[end_rel + 3..];
        } else {
            break;
        }
    }
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if end > start {
            candidates.push(text[start..=end].to_owned());
        }
    }

    let mut plain_candidates: Vec<String> = Vec::new();
    for candidate in &candidates {
        if let Ok(value) = serde_json::from_str::<Value>(candidate.trim()) {
            if let Some(task) = generated_task_from_json_value(&value) {
                if !task.title.is_empty() {
                    return task;
                }
            }
            if let Some(inner) = generated_task_text_field(&value) {
                if inner.trim() != candidate.trim() {
                    plain_candidates.push(inner);
                }
            }
        }
    }

    let parse_plain = |plain: &str| -> GeneratedTask {
        let plain = plain.trim();
        let lines: Vec<&str> = plain.lines().collect();
        let label_value = |line: &str, labels: &[&str]| -> Option<String> {
            let trimmed = line.trim().trim_start_matches('#').trim();
            let lower = trimmed.to_ascii_lowercase();
            for label in labels {
                if let Some(rest) = lower.strip_prefix(label) {
                    let rest = rest.trim_start_matches([':', '-', ' ']);
                    // `rest` indexes into the lowercased copy, which has the
                    // same byte layout for the ASCII labels we match here.
                    let original_rest = trimmed
                        .get(trimmed.len() - rest.len()..)
                        .unwrap_or(rest)
                        .trim()
                        .trim_start_matches([':', '-'])
                        .trim()
                        .to_owned();
                    if !original_rest.is_empty() {
                        return Some(original_rest);
                    }
                    return Some(String::new());
                }
            }
            None
        };
        let title_idx = lines
            .iter()
            .position(|l| label_value(l, &["title"]).is_some());
        let desc_idx = lines.iter().position(|l| {
            label_value(l, &["description", "summary", "desc"]).is_some()
        });
        if let (Some(t_idx), Some(d_idx)) = (title_idx, desc_idx) {
            if d_idx > t_idx {
                let title = label_value(lines[t_idx], &["title"]).unwrap_or_default();
                let mut desc_parts: Vec<String> = Vec::new();
                if let Some(first) = label_value(lines[d_idx], &["description", "summary", "desc"]) {
                    if !first.is_empty() {
                        desc_parts.push(first);
                    }
                }
                for line in &lines[d_idx + 1..] {
                    desc_parts.push((*line).to_owned());
                }
                let description = desc_parts.join("\n").trim().to_owned();
                let title = clean_generated_title(&title);
                if !title.is_empty() {
                    return GeneratedTask {
                        title,
                        description,
                        priority: None,
                        labels: None,
                    };
                }
            }
        }
        // Heading / plain format: first non-empty line is the title, the
        // remainder is the Markdown description.
        if let Some(first_idx) = lines.iter().position(|l| !l.trim().is_empty()) {
            let title = clean_generated_title(lines[first_idx]);
            let description = lines[first_idx + 1..].join("\n").trim().to_owned();
            if !title.is_empty() {
                return GeneratedTask {
                    title,
                    description,
                    priority: None,
                    labels: None,
                };
            }
        }
        GeneratedTask {
            title: clean_generated_title(fallback_title),
            description: plain.to_owned(),
            priority: None,
            labels: None,
        }
    };

    for plain in &plain_candidates {
        let task = parse_plain(plain);
        if !task.title.is_empty() {
            return task;
        }
    }
    parse_plain(text)
}

fn extract_generate_text(value: &Value) -> String {
    // Real shape: `{"data": {"text": "...", "tokens": ..., "cost": ...}}`.
    // Tolerate unwrapped `{"text": ...}` and bare strings too.
    if let Some(text) = value
        .get("data")
        .and_then(|data| data.get("text"))
        .and_then(Value::as_str)
    {
        return text.to_owned();
    }
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Some(text) = value
        .get("data")
        .and_then(|data| data.get("content"))
        .map(text_from_content_part)
    {
        if !text.is_empty() {
            return text;
        }
    }
    if let Some(text) = value.get("content").map(text_from_content_part) {
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

struct SourceSessionInfo {
    card_id: String,
    project_id: String,
    session_id: String,
    source_title: String,
}

async fn load_source_session_info(
    state: &AppState,
    card_id: &str,
) -> Result<SourceSessionInfo, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let session_id: Option<String> = row.get("session_id");
    let Some(session_id) = session_id.filter(|s| !s.trim().is_empty()) else {
        return Err(bad_request("no session for card"));
    };
    Ok(SourceSessionInfo {
        card_id: row.get("id"),
        project_id: row.get("project_id"),
        session_id,
        source_title: row.get("title"),
    })
}

/// Summarize a card's session into a draft task via the session's own model
/// (`POST /api/session/{id}/generate`). That endpoint is transient — it does
/// not mutate session history — and this handler never prompts the source
/// session. Nothing is persisted: the caller previews/edits the draft and
/// only saving a card creates anything.
async fn generate_task_value(
    state: &AppState,
    info: &SourceSessionInfo,
    payload: &Value,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let mut prompt = String::from(
        "Summarize the conversation in this session into a new task card.\n\
         Respond with JSON only, in exactly this shape:\n\
         {\"title\": \"<short, specific task title>\", \"description\": \"<Markdown description>\"}\n\
         The title must be a short, specific task title. \
         The description must be Markdown summarizing the conversation: context, \
         decisions made, relevant details, and suggested next steps. \
         Do not add any commentary outside the JSON.",
    );
    if !info.source_title.trim().is_empty() {
        prompt.push_str(&format!(
            "\nThe source card was titled: {}",
            info.source_title.trim()
        ));
    }
    if let Some(extra) = payload
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        prompt.push_str(&format!("\nAdditional instruction: {extra}"));
    }
    let upstream = state
        .oc_post(
            &format!("/api/session/{}/generate", info.session_id),
            &json!({ "prompt": prompt }),
        )
        .await
        .map_err(bad_gateway)?;
    let raw_text = extract_generate_text(&upstream);
    let task = parse_generated_task_text(&raw_text, "New task from session");
    let labels = task.labels.unwrap_or_else(|| json!([]));
    let priority = task
        .priority
        .clone()
        .or_else(|| payload_string_field(payload, &["priority"]))
        .unwrap_or_else(|| "medium".to_owned());
    Ok(json!({
        "title": task.title,
        "description": task.description,
        "summary": task.description,
        "text": raw_text,
        "data": {
            "title": task.title,
            "description": task.description,
            "text": raw_text,
            "session_id": info.session_id,
            "source_session_id": info.session_id,
        },
        "priority": priority,
        "labels": labels,
        "session_id": info.session_id,
        "source_session_id": info.session_id,
        "source_card_id": info.card_id,
        "card_id": info.card_id,
        "project_id": info.project_id,
    }))
}

async fn post_card_session_generate(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    payload: Option<Json<Value>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let payload = payload.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let info = load_source_session_info(&state, &card_id).await?;
    Ok(Json(generate_task_value(&state, &info, &payload).await?))
}

/// Session-addressed variant: resolve the card that owns the session, then
/// generate exactly as the card-addressed handler does.
async fn post_session_generate_passthrough(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(session_id): AxumPath<String>,
    payload: Option<Json<Value>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let payload = payload.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let row = sqlx::query(
        "SELECT * FROM cards WHERE session_id = ? ORDER BY created_at ASC, rowid ASC LIMIT 1",
    )
    .bind(&session_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let info = SourceSessionInfo {
        card_id: row.get("id"),
        project_id: row.get("project_id"),
        session_id: session_id.clone(),
        source_title: row.get("title"),
    };
    Ok(Json(generate_task_value(&state, &info, &payload).await?))
}

/// Dual-purpose sibling of `session-generate`: with no `title` in the
/// payload it returns the same generated draft; with a `title` (the edited
/// form being saved) it creates the new card in Backlog, linked to the
/// source session via `source_session_id`/`source_card_id`.
async fn post_card_create_task_from_session(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    payload: Option<Json<Value>>,
) -> Result<axum::response::Response, (StatusCode, Json<Value>)> {
    let payload = payload.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let info = load_source_session_info(&state, &card_id).await?;
    let title = payload_string_field(&payload, &["title"]).unwrap_or_default();
    if title.is_empty() {
        return Ok(Json(generate_task_value(&state, &info, &payload).await?).into_response());
    }
    let mut create_payload = json!({
        "project_id": info.project_id,
        "title": title,
        "description": payload.get("description").and_then(Value::as_str).unwrap_or_default(),
        "priority": payload_string_field(&payload, &["priority"]).unwrap_or_else(|| "medium".to_owned()),
        "labels": payload.get("labels").cloned().unwrap_or_else(|| json!([])),
        "source_session_id": info.session_id,
        "source_card_id": info.card_id,
    });
    // A caller-supplied list is honoured by create_card; otherwise it
    // defaults to the project's Backlog list.
    if let Some(list_id) = payload_string_field(&payload, &["list_id"]) {
        create_payload["list_id"] = json!(list_id);
    }
    // Forward pin presence (including explicit null/empty = unassigned) so
    // create_card can apply the project default only when no key was sent.
    for key in [
        "pinned_agent_id",
        "pinnedAgentId",
        "pinned_agent_slug",
        "agent_slug",
    ] {
        if let Some(value) = payload.get(key) {
            create_payload[key] = value.clone();
        }
    }
    match create_card(State(state), user, Json(create_payload)).await {
        Ok(response) => Ok(response.into_response()),
        Err(err) => Err(err),
    }
}

async fn list_opencode_permissions(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // `/api/permission/request` is location-directory-scoped upstream:
    // an unscoped fetch only sees host-global requests. Merge the
    // unscoped listing (kept for host-global requests) with one scoped
    // listing per distinct session location (card worktree, else
    // project directory) across all cards that have a session, deduped
    // by request id. Sessions still missed are retried per-session.
    // A 502 is returned only when every fetch fails.
    let rows = sqlx::query(
        "SELECT c.session_id AS session_id, \
         c.worktree_dir AS worktree_dir, \
         COALESCE(p.directory, '') AS project_directory \
         FROM cards c LEFT JOIN projects p ON p.id = c.project_id \
         WHERE c.session_id IS NOT NULL AND c.session_id != '' \
         ORDER BY c.created_at ASC, c.rowid ASC",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let mut locations: Vec<String> = Vec::new();
    let mut session_ids: Vec<String> = Vec::new();
    for row in &rows {
        let session_id: String = row.get("session_id");
        if !session_ids.contains(&session_id) {
            session_ids.push(session_id);
        }
        let project_directory: String = row.get("project_directory");
        if let Some(location) = permission_location_directory(
            row.get::<Option<String>, _>("worktree_dir").as_deref(),
            Some(project_directory.as_str()),
        ) {
            if !locations.contains(&location) {
                locations.push(location);
            }
        }
    }

    let mut merged: Vec<Value> = Vec::new();
    let mut any_success = false;
    let mut first_error: Option<String> = None;
    match fetch_permission_requests(&state, None).await {
        Ok(items) => {
            any_success = true;
            merge_permission_requests(&mut merged, items);
        }
        Err(err) => first_error = Some(err),
    }
    for location in &locations {
        match fetch_permission_requests(&state, Some(location)).await {
            Ok(items) => {
                any_success = true;
                merge_permission_requests(&mut merged, items);
            }
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }
    for session_id in &session_ids {
        let found = merged.iter().any(|item| {
            permission_session_id(item) == Some(session_id.as_str())
                && permission_request_id(item).is_some()
        });
        if found {
            continue;
        }
        if let Ok(items) = fetch_session_permission_requests(&state, session_id).await {
            any_success = true;
            let matching: Vec<Value> = items
                .into_iter()
                .filter(|item| match permission_session_id(item) {
                    Some(id) => id == session_id.as_str(),
                    None => true,
                })
                .collect();
            merge_permission_requests(&mut merged, matching);
        }
    }
    if !any_success {
        return Err(bad_gateway(
            first_error.unwrap_or_else(|| "opencode request failed".to_owned()),
        ));
    }
    Ok(Json(json!({ "data": merged })))
}

async fn get_card_session_permissions(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let session_id: Option<String> = row.get("session_id");
    let Some(session_id) = session_id.filter(|s| !s.trim().is_empty()) else {
        return Err(bad_request("no session for card"));
    };
    // Fetch scoped to this card's session location (worktree, else
    // project directory): the upstream listing is directory-scoped,
    // so the old unscoped fetch missed dispatched sessions entirely.
    let project_id: String = row.get("project_id");
    let worktree_dir: Option<String> = row
        .try_get::<Option<String>, _>("worktree_dir")
        .ok()
        .flatten();
    let project_directory = state.project_directory(&project_id).await?;
    let location = permission_location_directory(
        worktree_dir.as_deref(),
        project_directory.as_deref(),
    );
    let mut filtered: Vec<Value> = Vec::new();
    let mut scoped_error: Option<String> = None;
    match fetch_permission_requests(&state, location.as_deref()).await {
        Ok(items) => {
            filtered = items
                .into_iter()
                .filter(|item| permission_session_id(item) == Some(session_id.as_str()))
                .collect();
        }
        Err(err) => scoped_error = Some(err),
    }
    if filtered.is_empty() {
        // Per-session fallback: the host answers
        // `/api/session/{id}/permission` unscoped. Only surface its
        // failure as 502 when the scoped fetch failed too.
        match fetch_session_permission_requests(&state, &session_id).await {
            Ok(items) => {
                let matching: Vec<Value> = items
                    .into_iter()
                    .filter(|item| match permission_session_id(item) {
                        Some(id) => id == session_id.as_str(),
                        None => true,
                    })
                    .collect();
                merge_permission_requests(&mut filtered, matching);
            }
            Err(_) => {
                if let Some(err) = scoped_error.take() {
                    return Err(bad_gateway(err));
                }
            }
        }
    }
    Ok(Json(json!({ "data": filtered })))
}

async fn reply_opencode_permission(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath((session_id, request_id)): AxumPath<(String, String)>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let decision = payload
        .get("decision")
        .or_else(|| payload.get("reply"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(decision, "once" | "always" | "reject") {
        return Err(bad_request("invalid reply"));
    }
    let upstream = state
        .oc_post(
            &format!("/api/session/{session_id}/permission/{request_id}/reply"),
            &json!({ "decision": decision }),
        )
        .await
        .map_err(bad_gateway)?;
    if upstream.is_null() {
        Ok(Json(json!({})))
    } else {
        Ok(Json(upstream))
    }
}

fn push_question_item(
    items: &mut Vec<Value>,
    seen: &mut HashSet<String>,
    item: Value,
) {
    let session_id =
        pending_question_str(&item, &["sessionID", "sessionId", "session_id"])
            .unwrap_or_default();
    let id = pending_question_str(&item, &["id", "requestID", "requestId", "formID"])
        .unwrap_or_default();
    if seen.insert(format!("{session_id}\0{id}")) {
        items.push(item);
    }
}

/// List pending agent questions/forms, mirroring the permissions inbox:
/// per-session v2 form lists for every card session on the board
/// (authoritative; the global `/api/form` list is scoped to the
/// service's default location), merged with the global v2 and legacy
/// question lists. Individual upstream failures are ignored — a missing
/// route on an older OpenCode must not 502 the inbox — so this returns
/// `{"data": [...]}` (possibly empty) rather than the verbatim upstream
/// payload the permissions proxy returns.
async fn list_opencode_questions(
    State(state): State<AppState>,
    _user: AuthUser,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let session_ids: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT session_id FROM cards \
         WHERE session_id IS NOT NULL AND session_id != ''",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let mut items: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for session_id in &session_ids {
        if let Ok(value) = state
            .oc_get_value(&format!("/api/session/{session_id}/form"))
            .await
        {
            for item in pending_question_items(&value) {
                push_question_item(&mut items, &mut seen, item);
            }
        }
    }
    for path in ["/api/form", "/api/question/request"] {
        if let Ok(value) = state.oc_get_value(path).await {
            for item in pending_question_items(&value) {
                push_question_item(&mut items, &mut seen, item);
            }
        }
    }
    Ok(Json(json!({ "data": items })))
}

/// Field keys (`q0`, …) of a pending form, fetched from the per-session
/// list; empty when the form/routes are unavailable.
async fn pending_form_field_keys(
    state: &AppState,
    session_id: &str,
    request_id: &str,
) -> Vec<String> {
    let Ok(value) = state
        .oc_get_value(&format!("/api/session/{session_id}/form"))
        .await
    else {
        return Vec::new();
    };
    for item in pending_question_items(&value) {
        if pending_question_str(&item, &["id", "requestID", "requestId", "formID"])
            == Some(request_id)
        {
            if let Some(fields) = item.get("fields").and_then(Value::as_array) {
                return fields
                    .iter()
                    .filter_map(|field| pending_question_str(field, &["key"]))
                    .map(str::to_owned)
                    .collect();
            }
        }
    }
    Vec::new()
}

fn question_answer_value_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(question_answer_value_to_string)
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

/// Normalise a question reply payload into the v2 form-answer object
/// (`{field_key: value}`). Accepts `{"answer": {...}}` verbatim, a plain
/// string/number/boolean/array under `answer`/`answers`/`text` (wrapped
/// under the form's field keys, in order), and `{"key", "answer"}` items.
async fn question_answer_object(
    state: &AppState,
    session_id: &str,
    request_id: &str,
    payload: &Value,
) -> Result<serde_json::Map<String, Value>, (StatusCode, Json<Value>)> {
    let required = || bad_request("answer is required");
    for key in ["answer", "answers", "text"] {
        let Some(value) = payload.get(key) else {
            continue;
        };
        match value {
            Value::Object(map) => {
                if map.is_empty() {
                    return Err(required());
                }
                return Ok(map.clone());
            }
            Value::String(s) => {
                let text = s.trim();
                if text.is_empty() {
                    return Err(required());
                }
                let field_keys =
                    pending_form_field_keys(state, session_id, request_id).await;
                let field_key = field_keys
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "q0".to_owned());
                let mut map = serde_json::Map::new();
                map.insert(field_key, json!(text));
                return Ok(map);
            }
            Value::Array(values) => {
                if values.is_empty() {
                    return Err(required());
                }
                let field_keys =
                    pending_form_field_keys(state, session_id, request_id).await;
                let mut map = serde_json::Map::new();
                for (index, entry) in values.iter().enumerate() {
                    if let Some(obj) = entry.as_object() {
                        if let Some(field_key) =
                            obj.get("key").and_then(Value::as_str)
                        {
                            let answered = obj
                                .get("answer")
                                .or_else(|| obj.get("value"))
                                .cloned()
                                .unwrap_or(Value::Null);
                            if !answered.is_null() {
                                map.insert(field_key.to_owned(), answered);
                            }
                            continue;
                        }
                        for (k, v) in obj {
                            map.insert(k.clone(), v.clone());
                        }
                        continue;
                    }
                    let field_key = field_keys
                        .get(index)
                        .cloned()
                        .unwrap_or_else(|| format!("q{index}"));
                    map.insert(field_key, entry.clone());
                }
                if map.is_empty() {
                    return Err(required());
                }
                return Ok(map);
            }
            Value::Null => {
                return Err(required());
            }
            other => {
                let field_keys =
                    pending_form_field_keys(state, session_id, request_id).await;
                let field_key = field_keys
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "q0".to_owned());
                let mut map = serde_json::Map::new();
                map.insert(field_key, other.clone());
                return Ok(map);
            }
        }
    }
    Err(required())
}

/// Reply to a pending agent question (v2 form reply), mirroring the
/// permissions reply proxy. On success a card blocked by the question
/// returns to In Progress (its paused session resumes on the answer);
/// the card's `board` CLI token is intentionally left valid so the
/// resumed agent can keep using it.
async fn reply_opencode_question(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath((session_id, request_id)): AxumPath<(String, String)>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let answer = question_answer_object(&state, &session_id, &request_id, &payload).await?;
    let answer_summary = answer
        .iter()
        .map(|(key, value)| format!("{key}: {}", question_answer_value_to_string(value)))
        .collect::<Vec<_>>()
        .join(", ");
    let upstream_result = state
        .oc_post(
            &format!("/api/session/{session_id}/form/{request_id}/reply"),
            &json!({ "answer": answer.clone() }),
        )
        .await;
    let upstream = match upstream_result {
        Ok(value) => value,
        Err(err) if err.contains("404") => {
            // Legacy fallback for servers without the v2 form endpoints:
            // POST /api/question/{requestID}/reply {"answers": [[...], ...]}.
            let legacy_answers: Vec<Value> = answer
                .values()
                .map(|value| json!([question_answer_value_to_string(value)]))
                .collect();
            match state
                .oc_post(
                    &format!("/api/question/{request_id}/reply"),
                    &json!({ "answers": legacy_answers }),
                )
                .await
            {
                Ok(value) => value,
                Err(_) => return Err(bad_gateway(err)),
            }
        }
        Err(err) => return Err(bad_gateway(err)),
    };

    // Resume the card this session belongs to, if it was blocked waiting
    // for exactly this answer.
    let card_row = sqlx::query(
        "SELECT * FROM cards WHERE session_id = ? \
         ORDER BY created_at ASC, rowid ASC LIMIT 1",
    )
    .bind(&session_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    if let Some(card_row) = card_row {
        let card_id: String = card_row.get("id");
        let project_id: String = card_row.get("project_id");
        let list_id: String = card_row.get("list_id");
        if card_list_kind(&state.pool, &list_id).await?.as_deref() == Some("blocked") {
            if let Some(in_progress_id) =
                list_id_for_kind(&state.pool, &project_id, "in_progress").await?
            {
                let now = Utc::now().to_rfc3339();
                sqlx::query(
                    "UPDATE cards SET list_id = ?, last_error = NULL, \
                     session_seen_active = 1, updated_at = ? WHERE id = ?",
                )
                .bind(&in_progress_id)
                .bind(&now)
                .bind(&card_id)
                .execute(&state.pool)
                .await
                .map_err(internal_error)?;
            }
        }
        post_outcome_comment(
            &state.pool,
            &card_id,
            &format!("Question answered by {}: {answer_summary}", user.name),
        )
        .await;
        publish_board_changed(&state, &project_id, Some(&card_id));
    }

    if upstream.is_null() {
        Ok(Json(json!({})))
    } else {
        Ok(Json(upstream))
    }
}

/// Run a git command in `dir`; returns (success, stdout+stderr combined).
async fn run_git(dir: &str, args: &[&str]) -> (bool, String) {
    let mut command = tokio::process::Command::new("git");
    command.arg("-C").arg(dir).args(args);
    for (key, value) in [
        ("GIT_AUTHOR_NAME", "opencode-board"),
        ("GIT_COMMITTER_NAME", "opencode-board"),
        ("GIT_AUTHOR_EMAIL", "board@local"),
        ("GIT_COMMITTER_EMAIL", "board@local"),
    ] {
        if std::env::var_os(key).is_none() {
            command.env(key, value);
        }
    }
    match command.output().await {
        Ok(output) => {
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            (output.status.success(), combined)
        }
        Err(err) => (false, format!("failed to run git: {err}")),
    }
}

/// Parse a manually-set `landing_status` value (PATCH payloads and
/// coordinator-chat actions). Outer `None` = the caller only invokes
/// this when the field is present; the inner `None` means "clear the
/// status" (explicit null / empty / "clear"). `"landing"` is owned by
/// the running landing job and can never be set manually.
fn parse_landing_status_field(value: &Value) -> Result<Option<String>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(text) = value.as_str() else {
        return Err("landing_status must be one of landed, failed, or null".to_owned());
    };
    match text.trim().to_ascii_lowercase().as_str() {
        "" | "clear" | "none" | "null" => Ok(None),
        "landed" => Ok(Some("landed".to_owned())),
        "failed" => Ok(Some("failed".to_owned())),
        "landing" | "needs-input" => Err(format!(
            "landing_status \"{}\" is set by the landing job and cannot be set manually",
            text.trim().to_ascii_lowercase()
        )),
        _ => Err("landing_status must be one of landed, failed, or null".to_owned()),
    }
}

/// Parse a `landing_commit`/`landing_branch` text field. Outer `None`
/// = field absent (keep the stored value); `Some(None)` = clear it
/// (explicit null/empty); `Some(Some(text))` = set it.
fn parse_landing_text_field(value: &Value, field: &str) -> Result<Option<Option<String>>, String> {
    if value.is_null() {
        return Ok(Some(None));
    }
    let Some(text) = value.as_str() else {
        return Err(format!("{field} must be a string or null"));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        Ok(Some(None))
    } else {
        Ok(Some(Some(trimmed.to_owned())))
    }
}

/// The optional human explanation carried alongside a manual landing
/// update (`reason`, also accepting `body`/`comment`/`note`).
fn landing_reason_from(action: &Value) -> Option<String> {
    action_str_first(action, &["reason", "body", "comment", "note"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Outcome-comment body for a manual "landed" marking, mirroring the
/// automatic landing success comment for the commit-carrying cases.
fn landed_comment_body(
    commit: &Option<String>,
    branch: &Option<String>,
    reason: Option<&str>,
) -> String {
    let reason = reason.map(str::trim).filter(|s| !s.is_empty());
    match (commit, branch, reason) {
        (Some(commit), _, Some(reason)) => {
            let short: String = commit.chars().take(7).collect();
            format!("Marked landed as {short} ({commit}): {reason}")
        }
        (Some(commit), _, None) => {
            let short: String = commit.chars().take(7).collect();
            format!("Marked landed as {short} ({commit}): landed in another commit.")
        }
        (None, Some(branch), Some(reason)) => format!("Marked landed {branch}: {reason}"),
        (None, Some(branch), None) => {
            format!("Marked landed {branch}: landed in another commit.")
        }
        (None, None, Some(reason)) => format!("Marked landed: {reason}"),
        (None, None, None) => "Marked landed: landed in another commit.".to_owned(),
    }
}

/// Outcome-comment body for a manual "failed" marking.
fn landing_failed_comment_body(reason: Option<&str>) -> String {
    match reason.map(str::trim).filter(|s| !s.is_empty()) {
        Some(reason) => format!("Landing marked failed: {reason}"),
        None => "Landing marked failed.".to_owned(),
    }
}

/// Done-list id for the String-error (chat action) contexts.
async fn done_list_id(pool: &SqlitePool, project_id: &str) -> Result<String, String> {
    match list_id_for_kind(pool, project_id, "done").await {
        Ok(Some(id)) => Ok(id),
        Ok(None) => Err("done list missing".to_owned()),
        Err((_, body)) => Err(body
            .0
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("internal error")
            .to_owned()),
    }
}

/// Apply a manual landing-pill update to a card in `project_id` (the
/// shared core of the coordinator-chat `mark_landed` /
/// `update_landing_status` actions): records status/commit/branch,
/// moves the card to Done when the resulting status is "landed"
/// (mirroring the automatic landing success tail, including token
/// revocation), and posts the outcome comment *before* flipping the
/// status so observers never see the new pill without its explanation.
/// `status_update`/`commit_update`/`branch_update` use the
/// outer-`None`-means-keep convention of the `parse_landing_*` helpers.
#[allow(clippy::too_many_arguments)]
async fn apply_landing_update(
    state: &AppState,
    project_id: &str,
    card_id_raw: &str,
    status_update: Option<Option<String>>,
    commit_update: Option<Option<String>>,
    branch_update: Option<Option<String>>,
    reason: Option<String>,
    op: &str,
) -> Result<Value, String> {
    let row = fetch_card_in_project(&state.pool, project_id, card_id_raw)
        .await?
        .ok_or_else(|| "card not found".to_owned())?;
    let card_id: String = row.get("id");
    let current_status: Option<String> = row
        .try_get::<Option<String>, _>("landing_status")
        .ok()
        .flatten();
    let current_commit: Option<String> = row
        .try_get::<Option<String>, _>("landing_commit")
        .ok()
        .flatten();
    let current_branch: Option<String> = row
        .try_get::<Option<String>, _>("landing_branch")
        .ok()
        .flatten();
    if current_status.as_deref() == Some("landing") {
        return Err("landing in progress".to_owned());
    }
    let new_status = match &status_update {
        Some(status) => status.clone(),
        None => current_status.clone(),
    };
    let new_commit = match &commit_update {
        Some(commit) => commit.clone(),
        None => current_commit.clone(),
    };
    let new_branch = match &branch_update {
        Some(branch) => branch.clone(),
        None => current_branch.clone(),
    };

    let now = Utc::now().to_rfc3339();
    if new_status.as_deref() == Some("landed") {
        let done_id = done_list_id(&state.pool, project_id).await?;
        if current_status.as_deref() != Some("landed") {
            post_outcome_comment(
                &state.pool,
                &card_id,
                &landed_comment_body(&new_commit, &new_branch, reason.as_deref()),
            )
            .await;
        }
        sqlx::query(
            "UPDATE cards SET landing_status = 'landed', landing_commit = ?, \
             landing_branch = ?, list_id = ?, permission_pending = 0, \
             permission_request_id = NULL, updated_at = ? \
             WHERE id = ? AND project_id = ?",
        )
        .bind(&new_commit)
        .bind(&new_branch)
        .bind(&done_id)
        .bind(&now)
        .bind(&card_id)
        .bind(project_id)
        .execute(&state.pool)
        .await
        .map_err(|err| err.to_string())?;
        revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
    } else {
        if new_status.as_deref() == Some("failed") && current_status.as_deref() != Some("failed") {
            post_outcome_comment(
                &state.pool,
                &card_id,
                &landing_failed_comment_body(reason.as_deref()),
            )
            .await;
        }
        sqlx::query(
            "UPDATE cards SET landing_status = ?, landing_commit = ?, \
             landing_branch = ?, updated_at = ? WHERE id = ? AND project_id = ?",
        )
        .bind(&new_status)
        .bind(&new_commit)
        .bind(&new_branch)
        .bind(&now)
        .bind(&card_id)
        .bind(project_id)
        .execute(&state.pool)
        .await
        .map_err(|err| err.to_string())?;
    }
    Ok(json!({
        "op": op,
        "status": "ok",
        "card_id": card_id,
        "landing_status": new_status,
        "landing_commit": new_commit,
        "landing_branch": new_branch,
    }))
}

/// How approval lands a ticket, per the target project's landing
/// instructions. Discovery precedence (see `discover_landing`): the
/// local `.opencode/landing.md` in the main checkout, then the
/// structured AGENTS.md `## Landing` section, then a plan inferred
/// from the project guidance; when none is confident the user is
/// asked and their choice is persisted locally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LandingStrategy {
    Merge,
    Squash,
    RebaseFastForward,
    MarkDoneOnly,
}

impl LandingStrategy {
    fn as_str(self) -> &'static str {
        match self {
            LandingStrategy::Merge => "merge",
            LandingStrategy::Squash => "squash",
            LandingStrategy::RebaseFastForward => "rebase-ff",
            LandingStrategy::MarkDoneOnly => "mark-done-only",
        }
    }
}

/// Normalise a strategy name (already lower-cased, `_`/` ` folded to
/// `-` by the caller where applicable) to a strategy.
fn landing_strategy_from_name(norm: &str) -> Option<LandingStrategy> {
    match norm {
        "merge" | "merge-commit" => Some(LandingStrategy::Merge),
        "squash" | "squash-merge" => Some(LandingStrategy::Squash),
        "rebase-ff" | "rebase+ff" | "rebase-fast-forward" | "rebase" | "fast-forward"
        | "ff-only" => Some(LandingStrategy::RebaseFastForward),
        "mark-done-only" | "mark-done" | "markdoneonly" | "done-only" => {
            Some(LandingStrategy::MarkDoneOnly)
        }
        _ => None,
    }
}

/// Where a landing plan came from (discovery precedence order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LandingOrigin {
    /// Per-project landing settings saved in the board database (edited
    /// via project settings API/UI or coordinator actions). Highest
    /// precedence and never editable from a ticket worktree.
    ProjectConfig,
    /// `<main>/.opencode/landing.md` — local board workflow state in
    /// the main checkout, authoritative, never read from a ticket
    /// worktree.
    LocalConfig,
    /// Structured `## Landing` section in AGENTS.md (main checkout
    /// authoritative, ticket worktree only as fallback).
    AgentsMd,
    /// Inferred from the whole project guidance when no structured
    /// plan exists. Persisted to the local file after a successful
    /// landing so the next approval is deterministic.
    Inferred,
}

impl LandingOrigin {
    fn describe(self) -> &'static str {
        match self {
            LandingOrigin::ProjectConfig => "project landing settings",
            LandingOrigin::LocalConfig => "local .opencode/landing.md",
            LandingOrigin::AgentsMd => "AGENTS.md landing section",
            LandingOrigin::Inferred => "inferred landing plan",
        }
    }
}

/// The board-parsed/configured landing instructions for a landing run.
#[derive(Clone, Debug)]
struct LandingInstructions {
    /// Path of the source actually used (main checkout wins; ticket
    /// worktree is only a fallback for AGENTS.md when main has none).
    source_path: String,
    strategy: LandingStrategy,
    test_commands: Vec<String>,
    conflict_policy: Option<String>,
    /// Landing-relevant worktree requirements (defaults preserve the
    /// existing preflight: clean worktree + commits ahead of base).
    require_clean_worktree: bool,
    require_commits_ahead: bool,
    origin: LandingOrigin,
    /// Evidence lines (`path: text`) behind an inferred plan; empty
    /// for structured sources.
    evidence: Vec<String>,
}

impl LandingInstructions {
    fn describe(&self) -> String {
        let tests = if self.test_commands.is_empty() {
            "none listed".to_owned()
        } else {
            self.test_commands
                .iter()
                .map(|c| format!("`{c}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "strategy={} test-command(s)=[{tests}] conflict-policy={}",
            self.strategy.as_str(),
            self.conflict_policy.as_deref().unwrap_or("none listed")
        )
    }
}

/// Is a landing plan explicitly present in project files (local
/// `.opencode/landing.md` in the main checkout, or a valid structured
/// `## Landing` section in AGENTS.md)? These projects are already
/// configured, so they are never asked the first-run setup prompt.
/// Inference alone is *not* explicit configuration.
fn explicit_landing_plan_present(main_dir: &str, worktree: Option<&str>) -> bool {
    if local_landing_path(main_dir).is_file() {
        return true;
    }
    let mut candidates = vec![Path::new(main_dir).join("AGENTS.md")];
    if let Some(worktree) = worktree.map(str::trim).filter(|w| !w.is_empty()) {
        candidates.push(Path::new(worktree).join("AGENTS.md"));
    }
    for candidate in candidates {
        if candidate.is_file() {
            let source = candidate.display().to_string();
            if let Ok(content) = std::fs::read_to_string(&candidate) {
                if parse_landing_instructions(&content, &source).is_ok() {
                    return true;
                }
            }
            return false;
        }
    }
    false
}

fn landing_setup_discovered_json(
    main_dir: &str,
    worktree: Option<&str>,
    settings: &ProjectSettings,
) -> Value {
    let worktree = worktree.unwrap_or("");
    match discover_landing(main_dir, worktree, settings) {
        LandingDiscovery::Ready(instr) => json!({
            "available": true,
            "source": instr.source_path,
            "origin": instr.origin.describe(),
            "strategy": instr.strategy.as_str(),
            "test_commands": instr.test_commands,
            "conflict_policy": instr.conflict_policy,
            "require_clean_worktree": settings.landing.require_clean_worktree,
            "require_commits_ahead": settings.landing.require_commits_ahead,
            "pre_landing_command": settings.landing.pre_landing_command,
        }),
        LandingDiscovery::NeedsInput {
            reason,
            evidence,
            source_path,
        } => json!({
            "available": false,
            "reason": reason,
            "evidence": evidence,
            "source_path": source_path,
            "require_clean_worktree": settings.landing.require_clean_worktree,
            "require_commits_ahead": settings.landing.require_commits_ahead,
            "pre_landing_command": settings.landing.pre_landing_command,
        }),
    }
}

fn landing_setup_prompt_body(
    project_id: &str,
    discovery: &LandingDiscovery,
    settings: &ProjectSettings,
) -> String {
    let discovered = match discovery {
        LandingDiscovery::Ready(instr) => format!(
            "Discovered defaults: {} (source: {}, {}).",
            instr.describe(),
            instr.origin.describe(),
            instr.source_path
        ),
        LandingDiscovery::NeedsInput { reason, .. } => format!(
            "No confident landing plan was discovered yet: {reason}"
        ),
    };
    let clean = if settings.landing.require_clean_worktree {
        "required"
    } else {
        "not required"
    };
    let commits = if settings.landing.require_commits_ahead {
        "required"
    } else {
        "not required"
    };
    format!(
        "Landing setup for this project (first approval): no landing configuration or \
         acknowledgement has been recorded yet.\n\n\
         {discovered}\n\
         Worktree requirements: clean ticket worktree {clean}; at least one commit ahead \
         of main {commits}.\n\n\
         This approval proceeds with the discovered defaults so it is not blocked. \
         Choose how this project lands tickets (strategy merge/squash/rebase-ff/\
         mark-done-only, test command(s), conflict policy, worktree requirements):\n\
         - Configure project landing settings: PUT /api/projects/{project_id}/settings \
         with {{\"landing\":{{\"strategy\":\"merge|squash|rebase-ff|mark-done-only\",\
         \"test_commands\":[\"<command>\"],\"conflict_policy\":\"<policy>\",\
         \"require_clean_worktree\":true,\"require_commits_ahead\":true}}}} or use the \
         project landing settings UI;\n\
         - Or explicitly proceed with the discovered defaults: \
         POST /api/projects/{project_id}/landing-setup with {{\"use_defaults\":true}} \
         (also offered by the first-approval prompt in the board UI).\n\
         The acknowledgement is recorded once per project; subsequent approvals will \
         not prompt again. Settings remain editable later from project settings, the \
         main checkout remains authoritative (a ticket cannot rewrite its own landing \
         gate), and existing needs-input handling still applies when no plan is confident."
    )
}

fn short_commit_hash(full: &str) -> String {
    full.chars().take(7).collect()
}

fn strip_wrapping_backticks(value: &str) -> String {
    let trimmed = value.trim();
    match trimmed.strip_prefix('`').and_then(|v| v.strip_suffix('`')) {
        Some(inner) => inner.trim().to_owned(),
        None => trimmed.to_owned(),
    }
}

/// `(level, text)` for a Markdown ATX heading line, else `None`.
fn markdown_heading(line: &str) -> Option<(usize, String)> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with('#') {
        return None;
    }
    let level = trimmed.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.is_empty() && !rest.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    Some((level, rest.trim().to_owned()))
}

/// Parse the `## Landing` convention from AGENTS.md `content`.
///
/// Convention (canonical example: this repo's AGENTS.md §11): a
/// heading containing "landing" (case-insensitive) opens the section
/// (until a heading of the same or higher level); inside it the
/// board recognises, case-insensitively and with an optional bullet
/// or backticks around the key:
/// - `strategy: merge | squash | mark-done-only` (aliases accepted:
///   `mode:` for the key, `merge-commit`/`squash-merge`/`mark-done`)
/// - `test-command: <shell command>` — repeatable, run in order
/// - `conflict-policy: <text>` — quoted on the card when a merge
///   conflict aborts landing
///
/// A section with a test-command but no strategy defaults to `merge`.
/// Errors are human-readable and always name the source file: a
/// missing section, a section with no recognised keys, multiple
/// distinct strategies, an unknown strategy, or an empty
/// test-command are all *ambiguous* and must fail landing rather
/// than be guessed at. (Prose around the keys stays prose for
/// agents/humans; the board executes only these structured keys —
/// mechanism (b), chosen over (a) an instructed landing agent
/// because it is auditable, testable, and hermetic.)
fn parse_landing_instructions(
    content: &str,
    source_path: &str,
) -> Result<LandingInstructions, String> {
    parse_landing_keys(content, source_path, true, "AGENTS.md landing instructions")
}

/// Parse the local `.opencode/landing.md` format: the same structured
/// keys as the AGENTS.md section, but the whole file is the landing
/// plan (no heading required).
fn parse_local_landing_instructions(
    content: &str,
    source_path: &str,
) -> Result<LandingInstructions, String> {
    parse_landing_keys(content, source_path, false, "local landing instructions")
}

fn parse_landing_keys(
    content: &str,
    source_path: &str,
    require_heading: bool,
    label: &str,
) -> Result<LandingInstructions, String> {
    let mut in_landing = !require_heading;
    let mut landing_level = 0usize;
    let mut saw_landing = false;
    let mut saw_recognised = false;
    let mut in_fence = false;
    let mut strategies_raw: Vec<String> = Vec::new();
    let mut test_commands: Vec<String> = Vec::new();
    let mut conflict_policy: Option<String> = None;

    for line in content.lines() {
        let trimmed_start = line.trim_start();
        if trimmed_start.starts_with("```") || trimmed_start.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some((level, text)) = markdown_heading(line) {
            if text.to_ascii_lowercase().contains("landing") {
                in_landing = true;
                landing_level = level;
                saw_landing = true;
            } else if require_heading && in_landing && level <= landing_level {
                in_landing = false;
            }
            continue;
        }
        if !in_landing {
            continue;
        }
        let mut body = line.trim();
        for prefix in ["- ", "* ", "+ "] {
            if let Some(rest) = body.strip_prefix(prefix) {
                body = rest.trim();
                break;
            }
        }
        let Some((key, value)) = body.split_once(':') else {
            continue;
        };
        let key_norm = key
            .trim()
            .trim_matches('`')
            .trim()
            .to_ascii_lowercase()
            .replace('_', "-");
        let value = value.trim();
        match key_norm.as_str() {
            "strategy" | "mode" => {
                strategies_raw.push(value.to_owned());
                saw_recognised = true;
            }
            "test-command" | "test-commands" | "test" | "tests" => {
                let command = strip_wrapping_backticks(value);
                if command.is_empty() {
                    return Err(format!(
                        "ambiguous {label} in {source_path}: \
                         a `test-command:` line in the Landing section has an empty value"
                    ));
                }
                test_commands.push(command);
                saw_recognised = true;
            }
            "conflict-policy" => {
                let policy = strip_wrapping_backticks(value);
                if !policy.is_empty() {
                    match &conflict_policy {
                        None => conflict_policy = Some(policy),
                        Some(existing) if *existing == policy => {}
                        Some(existing) => {
                            return Err(format!(
                                "ambiguous {label} in {source_path}: \
                                 conflicting conflict-policy lines ({existing:?} vs {policy:?}) \
                                 in the Landing section"
                            ));
                        }
                    }
                    saw_recognised = true;
                }
            }
            _ => {}
        }
    }

    if require_heading && !saw_landing {
        return Err(format!(
            "no landing section found in {source_path}: no heading containing \"Landing\" \
             was found, so the board has no AGENTS.md landing instructions to follow"
        ));
    }
    if !saw_recognised {
        return Err(format!(
            "ambiguous {label} in {source_path}: the Landing section \
             contains no recognised `strategy:` / `test-command:` / `conflict-policy:` \
             lines, so landing would have to guess"
        ));
    }

    let mut distinct: Vec<LandingStrategy> = Vec::new();
    for raw in &strategies_raw {
        let norm = raw
            .trim()
            .trim_matches('`')
            .trim()
            .trim_end_matches(['.', ','])
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' '], "-");
        if norm.is_empty() {
            return Err(format!(
                "ambiguous {label} in {source_path}: \
                 a `strategy:` line in the Landing section has an empty value \
                 (allowed: merge, squash, rebase-ff, mark-done-only)"
            ));
        }
        let Some(strategy) = landing_strategy_from_name(&norm) else {
            return Err(format!(
                "ambiguous {label} in {source_path}: unknown \
                 landing strategy `{norm}` (allowed: merge, squash, rebase-ff, mark-done-only)"
            ));
        };
        if !distinct.contains(&strategy) {
            distinct.push(strategy);
        }
    }
    if distinct.len() > 1 {
        let names: Vec<&str> = distinct.iter().map(|s| s.as_str()).collect();
        return Err(format!(
            "ambiguous {label} in {source_path}: the Landing \
             section lists multiple different strategies ({}); keep exactly one",
            names.join(", ")
        ));
    }
    let strategy = distinct.first().copied().unwrap_or(LandingStrategy::Merge);

    Ok(LandingInstructions {
        source_path: source_path.to_owned(),
        strategy,
        test_commands,
        conflict_policy,
        require_clean_worktree: true,
        require_commits_ahead: true,
        origin: LandingOrigin::AgentsMd,
        evidence: Vec::new(),
    })
}

/// Path of the local landing config in the MAIN checkout. This is
/// local board-workflow state (not committed project docs): the
/// ticket-worktree copy is never read or written.
fn local_landing_path(main_dir: &str) -> PathBuf {
    Path::new(main_dir).join(".opencode").join("landing.md")
}

/// Outcome of landing discovery (see `discover_landing`).
enum LandingDiscovery {
    Ready(LandingInstructions),
    /// Nothing confident enough to execute: ask the user. The card
    /// stays in Review with `landing_status="needs-input"`.
    NeedsInput {
        reason: String,
        evidence: Vec<String>,
        source_path: Option<String>,
    },
}

/// Guidance sources consulted for inference, in order: the
/// authoritative AGENTS.md (main checkout, ticket worktree only as
/// fallback when main has none), then main-checkout supplements
/// (`docs/releasing.md`, `.opencode/memory.md`) — main only, so a
/// ticket cannot rewrite its own inference either.
fn inference_sources(main_dir: &str, worktree: &str) -> Vec<(PathBuf, String)> {
    let mut sources: Vec<(PathBuf, String)> = Vec::new();
    let agents_candidates = [
        Path::new(main_dir).join("AGENTS.md"),
        Path::new(worktree).join("AGENTS.md"),
    ];
    for candidate in &agents_candidates {
        if candidate.is_file() {
            if let Ok(content) = std::fs::read_to_string(candidate) {
                sources.push((candidate.clone(), content));
            }
            break;
        }
    }
    for rel in ["docs/releasing.md", ".opencode/memory.md"] {
        let candidate = Path::new(main_dir).join(rel);
        if candidate.is_file() {
            if let Ok(content) = std::fs::read_to_string(&candidate) {
                sources.push((candidate, content));
            }
        }
    }
    sources
}

/// Discover the landing instructions for a landing run, in precedence
/// order:
/// 1. Per-project landing settings saved in the board database
///    (edited via project settings API/UI or coordinator actions).
/// 2. Local `.opencode/landing.md` in the MAIN checkout only.
/// 3. Structured `## Landing` section in AGENTS.md (main checkout
///    authoritative; ticket-worktree copy only as fallback when main
///    has none, so a ticket cannot rewrite its own gate).
/// 4. A plan inferred from the whole project guidance
///    (`infer_landing_plan`) when confident.
/// 5. Otherwise `NeedsInput` — approval asks the user instead of
///    guessing (conflicting instructions are surfaced, not resolved
///    silently).
///
/// Project landing settings' worktree requirement toggles apply to
/// whichever plan wins; a fully configured project plan takes precedence
/// over file-based guidance (which remains the backward-compatible
/// fallback/import source).
fn discover_landing(
    main_dir: &str,
    worktree: &str,
    settings: &ProjectSettings,
) -> LandingDiscovery {
    let apply_requirements = |mut instr: LandingInstructions| -> LandingInstructions {
        instr.require_clean_worktree = settings.landing.require_clean_worktree;
        instr.require_commits_ahead = settings.landing.require_commits_ahead;
        instr
    };

    // 0. Per-project landing settings stored in the board.
    if settings.landing.is_plan_configured() {
        let landing = &settings.landing;
        return LandingDiscovery::Ready(LandingInstructions {
            source_path: "project settings".to_owned(),
            strategy: landing.strategy.unwrap_or(LandingStrategy::Merge),
            test_commands: landing.test_commands.clone(),
            conflict_policy: landing.conflict_policy.clone(),
            require_clean_worktree: landing.require_clean_worktree,
            require_commits_ahead: landing.require_commits_ahead,
            origin: LandingOrigin::ProjectConfig,
            evidence: Vec::new(),
        });
    }

    // 1. Local config in the main checkout.
    let local = local_landing_path(main_dir);
    if local.is_file() {
        let source = local.display().to_string();
        return match std::fs::read_to_string(&local) {
            Ok(content) => match parse_local_landing_instructions(&content, &source) {
                Ok(mut instr) => {
                    instr.origin = LandingOrigin::LocalConfig;
                    LandingDiscovery::Ready(apply_requirements(instr))
                }
                Err(err) => LandingDiscovery::NeedsInput {
                    reason: format!(
                        "{err}; fix {source} (exactly one `strategy:` plus any \
                         `test-command:` / `conflict-policy:` lines) or delete it, \
                         then approve again"
                    ),
                    evidence: Vec::new(),
                    source_path: Some(source),
                },
            },
            Err(err) => LandingDiscovery::NeedsInput {
                reason: format!("could not read local landing instructions at {source}: {err}"),
                evidence: Vec::new(),
                source_path: Some(source),
            },
        };
    }

    // 2. Structured AGENTS.md section (authoritative copy first).
    let agents_candidates = [
        Path::new(main_dir).join("AGENTS.md"),
        Path::new(worktree).join("AGENTS.md"),
    ];
    for candidate in &agents_candidates {
        if candidate.is_file() {
            let source = candidate.display().to_string();
            let content = match std::fs::read_to_string(candidate) {
                Ok(content) => content,
                Err(err) => {
                    return LandingDiscovery::NeedsInput {
                        reason: format!(
                            "could not read AGENTS.md landing instructions at {source}: {err}"
                        ),
                        evidence: Vec::new(),
                        source_path: Some(source),
                    };
                }
            };
            return match parse_landing_instructions(&content, &source) {
                Ok(instr) => LandingDiscovery::Ready(apply_requirements(instr)),
                Err(err) => match infer_landing_plan(&inference_sources(main_dir, worktree)) {
                    Ok(instr) => LandingDiscovery::Ready(apply_requirements(instr)),
                    Err((why, evidence)) => LandingDiscovery::NeedsInput {
                        reason: format!("{err}; inference was not confident: {why}"),
                        evidence,
                        source_path: Some(source),
                    },
                },
            };
        }
    }

    // No AGENTS.md anywhere: inference may still succeed from
    // main-checkout supplements (e.g. releasing docs).
    match infer_landing_plan(&inference_sources(main_dir, worktree)) {
        Ok(instr) => LandingDiscovery::Ready(apply_requirements(instr)),
        Err((why, evidence)) => LandingDiscovery::NeedsInput {
            reason: format!(
                "no AGENTS.md found in the main checkout ({}) or the ticket worktree ({}), \
                 and no local {} landing config exists; inference was not confident: {why}",
                agents_candidates[0].display(),
                agents_candidates[1].display(),
                local.display()
            ),
            evidence,
            source_path: None,
        },
    }
}

/// Is the text before `pos` (since the last sentence/clause break)
/// negating what follows? ("never a merge commit", "do not squash")
fn negated_before(haystack: &str, pos: usize) -> bool {
    let start = haystack[..pos]
        .rfind(['.', ',', ';', '\n'])
        .map(|i| i + 1)
        .unwrap_or(0);
    let window = &haystack[start..pos];
    [
        "never",
        "not ",
        "n't",
        "no ",
        "without",
        "instead of",
        "ignored",
        "ignores",
        "disregard",
    ]
    .iter()
    .any(|n| window.contains(n))
}

/// Is the clause after `pos` (up to the next `.`/`;`) negating what
/// precedes it? Handles trailing-negation phrasing such as
/// "Merge commits are ignored" (the semver/releasing context: the
/// negation follows the phrase, so `negated_before` alone misses it).
fn merge_negated_after(haystack: &str, pos: usize) -> bool {
    let end = haystack[pos..]
        .find(['.', ';'])
        .map(|i| pos + i)
        .unwrap_or(haystack.len());
    let clause = &haystack[pos..end.min(haystack.len())];
    clause.contains("ignored")
        || clause.contains("disregard")
        || clause.contains("not counted")
        || clause.contains("not used")
}

/// If the `merge` at `at` is part of an explicit Merge-strategy
/// phrase, return the index just past that phrase. Only explicit
/// phrasing counts — "merge commit(s)", "merge-commit(s)",
/// "merge strategy", or `strategy: merge` — so generic verbs such
/// as "Preferred: merge to main a commit whose subject is..."
/// never register a Merge signal.
fn explicit_merge_phrase_end(lower: &str, at: usize) -> Option<usize> {
    let after = &lower[at + "merge".len()..];
    for sep in ["-commits", " commits", "-commit", " commit", " strategy"] {
        if let Some(rest) = after.strip_prefix(sep) {
            if rest
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_')
            {
                return Some(at + "merge".len() + sep.len());
            }
        }
    }
    let before_trim = lower[..at].trim_end();
    let is_strategy_merge = (before_trim.ends_with("strategy:")
        || before_trim.ends_with("strategy is")
        || before_trim.ends_with("strategy="))
        && after
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-');
    if is_strategy_merge {
        return Some(at + "merge".len());
    }
    None
}

/// Does this snippet look like a runnable test command?
fn looks_like_test_command(command: &str) -> bool {
    let cmd = command
        .trim()
        .trim_matches('`')
        .trim()
        .trim_end_matches(['.', ','])
        .trim();
    if cmd.is_empty() || cmd.len() > 200 || cmd.split_whitespace().count() > 8 {
        return false;
    }
    let lower = cmd.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    let has_test_token = tokens.iter().any(|t| {
        let t = t.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != ':');
        t == "test"
            || t == "tests"
            || t.ends_with("-test")
            || t.ends_with("_test")
            || t.ends_with(":test")
            || t.starts_with("test:")
    });
    if lower.contains("cargo test")
        || lower.contains("go test")
        || lower.starts_with("pytest")
        || lower.starts_with("npm test")
        || lower.starts_with("npm run test")
        || lower.starts_with("pnpm test")
        || lower.starts_with("pnpm run test")
        || lower.starts_with("yarn test")
    {
        return true;
    }
    tokens.first().is_some_and(|first| *first == "make") && has_test_token
}

/// Infer a concrete landing plan from the whole project guidance.
///
/// Deterministic and auditable (no LLM): strategy signals are
/// recognised from explicit phrasing ("merge commit", "squash",
/// "rebase and fast-forward", "mark-done-only"), ignoring negated
/// mentions ("never a merge commit", "Merge commits are ignored")
/// and fenced examples. A bare `merge` verb is never a Merge signal
/// ("merge to main a commit..."); explicit phrasing is required,
/// and `merge --ff-only`/fast-forward merges map to the rebase-ff
/// family, not Merge. Test
/// commands come from explicit `test-command:` lines, backticked
/// commands and bare command lines that look like test gates.
/// Exactly one positive strategy plus (for executing strategies) at
/// least one test command is confident; anything else is an error
/// describing why, with the evidence lines collected.
fn infer_landing_plan(
    sources: &[(PathBuf, String)],
) -> Result<LandingInstructions, (String, Vec<String>)> {
    if sources.is_empty() {
        return Err((
            "no project guidance found to infer from".to_owned(),
            Vec::new(),
        ));
    }
    let mut strategies: Vec<LandingStrategy> = Vec::new();
    let mut evidence: Vec<String> = Vec::new();
    let mut test_commands: Vec<String> = Vec::new();
    let mut conflict_policy: Option<String> = None;

    let push_evidence = |evidence: &mut Vec<String>, line: String| {
        if !evidence.contains(&line) && evidence.len() < 12 {
            evidence.push(line);
        }
    };
    let add_strategy = |strategies: &mut Vec<LandingStrategy>,
                            evidence: &mut Vec<String>,
                            strategy: LandingStrategy,
                            line: String| {
        if !strategies.contains(&strategy) {
            strategies.push(strategy);
        }
        push_evidence(evidence, line);
    };

    for (path, content) in sources {
        let lower_content = content.to_ascii_lowercase();
        // Document-level rebase+ff signal (phrases often split across
        // lines in releasing docs): a non-negated "rebase" with a
        // fast-forward phrase nearby.
        if !strategies.contains(&LandingStrategy::RebaseFastForward) {
            let mut idx = 0usize;
            while let Some(pos) = lower_content[idx..].find("rebase") {
                let at = idx + pos;
                let window_start = at.saturating_sub(200);
                let window_end = (at + 200).min(lower_content.len());
                let nearby = &lower_content[window_start..window_end];
                let ff_nearby = nearby.contains("fast-forward")
                    || nearby.contains("fast forward")
                    || nearby.contains("ff-only")
                    || nearby.contains("rebase+ff")
                    || nearby.contains("rebase-ff");
                if ff_nearby && !negated_before(&lower_content, at) {
                    if let Some(line) = content.lines().find(|l| {
                        l.to_ascii_lowercase().contains("rebase")
                            || l.to_ascii_lowercase().contains("fast-forward")
                            || l.to_ascii_lowercase().contains("fast forward")
                    }) {
                        add_strategy(
                            &mut strategies,
                            &mut evidence,
                            LandingStrategy::RebaseFastForward,
                            format!("{}: {}", path.display(), line.trim()),
                        );
                    }
                    break;
                }
                idx = at + "rebase".len();
            }
        }

        let mut in_fence = false;
        for line in content.lines() {
            let trimmed_start = line.trim_start();
            if trimmed_start.starts_with("```") || trimmed_start.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            let lower = line.to_ascii_lowercase();
            let evidence_line = format!("{}: {}", path.display(), line.trim());

            // --- test commands (fenced or not) ---
            let mut body = line.trim();
            for prefix in ["- ", "* ", "+ "] {
                if let Some(rest) = body.strip_prefix(prefix) {
                    body = rest.trim();
                    break;
                }
            }
            let mut candidates: Vec<String> = Vec::new();
            if let Some((key, value)) = body.split_once(':') {
                let key_norm = key
                    .trim()
                    .trim_matches('`')
                    .trim()
                    .to_ascii_lowercase()
                    .replace('_', "-");
                if matches!(
                    key_norm.as_str(),
                    "test-command" | "test-commands" | "test" | "tests"
                ) {
                    let command = strip_wrapping_backticks(value.trim());
                    if !command.is_empty() {
                        candidates.push(command);
                    }
                }
            }
            let backtick_parts: Vec<&str> = line.split('`').collect();
            if backtick_parts.len() > 2 {
                for (i, part) in backtick_parts.iter().enumerate() {
                    if i % 2 == 1 {
                        let candidate = part.trim();
                        if looks_like_test_command(candidate) {
                            candidates.push(candidate.trim_end_matches(['.', ',']).to_owned());
                        }
                    }
                }
            } else if !body.contains('`') && looks_like_test_command(body) {
                candidates.push(body.trim_end_matches(['.', ',']).to_owned());
            }
            for command in candidates {
                if !test_commands.contains(&command) && test_commands.len() < 5 {
                    test_commands.push(command);
                    push_evidence(&mut evidence, evidence_line.clone());
                }
            }

            // --- conflict policy hint ---
            if conflict_policy.is_none()
                && lower.contains("conflict")
                && (lower.contains("union") || lower.contains("keep both"))
            {
                conflict_policy = Some(body.trim_end_matches(['.', ',']).to_owned());
            }

            if in_fence {
                continue;
            }

            // --- strategy signals (never from fenced examples) ---
            // rebase + fast-forward on the same line
            if let Some(pos) = lower.find("rebase") {
                let ff_context = lower.contains("fast-forward")
                    || lower.contains("fast forward")
                    || lower.contains("rebase+ff")
                    || lower.contains("rebase-ff")
                    || lower.contains("ff-only")
                    || lower.contains("rebase onto");
                if ff_context && !negated_before(&lower, pos) {
                    add_strategy(
                        &mut strategies,
                        &mut evidence,
                        LandingStrategy::RebaseFastForward,
                        evidence_line.clone(),
                    );
                }
            }
            // squash (word occurrence, not negated)
            let mut search_from = 0usize;
            while let Some(rel) = lower[search_from..].find("squash") {
                let at = search_from + rel;
                if !negated_before(&lower, at) {
                    add_strategy(
                        &mut strategies,
                        &mut evidence,
                        LandingStrategy::Squash,
                        evidence_line.clone(),
                    );
                    break;
                }
                search_from = at + "squash".len();
            }
            // merge: only explicit Merge-strategy phrasing counts
            // ("merge commit(s)", "merge-commit(s)", "merge
            // strategy", "strategy: merge"), never a bare/generic
            // `merge` verb ("merge to main a commit..."). Skips
            // "squash merge", "merge-base", negated mentions either
            // side ("never a merge commit", "Merge commits are
            // ignored" — the semver/releasing context), and maps
            // `merge --ff-only` / fast-forward merges to the
            // rebase-ff family instead of Merge.
            let mut search_from = 0usize;
            while let Some(rel) = lower[search_from..].find("merge") {
                let at = search_from + rel;
                let before = &lower[..at];
                let after = &lower[at + "merge".len()..];
                let is_squash_merge = before.ends_with("squash ")
                    || before.ends_with("squash-")
                    || before.ends_with("squash\n");
                if is_squash_merge || after.starts_with("-base") {
                    search_from = at + "merge".len();
                    continue;
                }
                let after_trim = after.trim_start_matches([' ', '\t', '`']);
                let is_ff_merge = after_trim.starts_with("--ff-only")
                    || after_trim.starts_with("-ff-only")
                    || after_trim.starts_with("--fast-forward")
                    || after_trim.starts_with("fast-forward")
                    || after_trim.starts_with("fast forward")
                    || before.ends_with("fast-forward ")
                    || before.ends_with("fast forward ")
                    || before.ends_with("fast-forward-")
                    || before.ends_with("fast-forward\n");
                if is_ff_merge {
                    if !negated_before(&lower, at)
                        && !merge_negated_after(&lower, at + "merge".len())
                    {
                        add_strategy(
                            &mut strategies,
                            &mut evidence,
                            LandingStrategy::RebaseFastForward,
                            evidence_line.clone(),
                        );
                        break;
                    }
                    search_from = at + "merge".len();
                    continue;
                }
                if let Some(phrase_end) = explicit_merge_phrase_end(&lower, at) {
                    if !negated_before(&lower, at)
                        && !merge_negated_after(&lower, phrase_end)
                    {
                        // Semver/release context ("Merge commits are
                        // ignored by the semver tool") additionally
                        // suppresses the phrase when the same
                        // sentence names semver and the trailing
                        // clause says ignored/not-counted.
                        let sentence_start = lower[..at]
                            .rfind(['.', ';'])
                            .map(|i| i + 1)
                            .unwrap_or(0);
                        let sentence_end = lower[phrase_end..]
                            .find(['.', ';'])
                            .map(|i| phrase_end + i)
                            .unwrap_or(lower.len());
                        let sentence = &lower[sentence_start..sentence_end];
                        let semver_ignored = sentence.contains("semver")
                            && (sentence.contains("ignore")
                                || sentence.contains("not counted")
                                || sentence.contains("disregard"));
                        if !semver_ignored {
                            add_strategy(
                                &mut strategies,
                                &mut evidence,
                                LandingStrategy::Merge,
                                evidence_line.clone(),
                            );
                            break;
                        }
                    }
                }
                search_from = at + "merge".len();
            }
            // mark-done-only phrases
            for phrase in [
                "mark-done-only",
                "mark done only",
                "markdoneonly",
                "approval alone",
            ] {
                if let Some(pos) = lower.find(phrase) {
                    if !negated_before(&lower, pos) {
                        add_strategy(
                            &mut strategies,
                            &mut evidence,
                            LandingStrategy::MarkDoneOnly,
                            evidence_line.clone(),
                        );
                    }
                    break;
                }
            }
        }
    }

    if strategies.len() > 1 {
        let names: Vec<&str> = strategies.iter().map(|s| s.as_str()).collect();
        return Err((
            format!(
                "conflicting landing strategies inferred from the project guidance ({})",
                names.join(", ")
            ),
            evidence,
        ));
    }
    let Some(strategy) = strategies.first().copied() else {
        return Err((
            "no discernible landing strategy in the project guidance".to_owned(),
            evidence,
        ));
    };
    if strategy != LandingStrategy::MarkDoneOnly && test_commands.is_empty() {
        return Err((
            "no discernible test command in the project guidance".to_owned(),
            evidence,
        ));
    }

    Ok(LandingInstructions {
        source_path: sources[0].0.display().to_string(),
        strategy,
        test_commands,
        conflict_policy,
        require_clean_worktree: true,
        require_commits_ahead: true,
        origin: LandingOrigin::Inferred,
        evidence,
    })
}

/// Render the local `.opencode/landing.md` file for a plan. The
/// structured keys come first (parseable by
/// `parse_local_landing_instructions`); provenance/evidence is quoted
/// with `>` so it can never be re-parsed as instructions.
fn render_local_landing(instr: &LandingInstructions, provenance: &str) -> String {
    let mut out = String::from(
        "# Landing\n\n\
         <!-- Local board landing workflow for this project, written by the board \
         landing job in the MAIN checkout. This is local state, not committed \
         project docs: do not commit it as part of a ticket branch. -->\n",
    );
    out.push_str(&format!("- strategy: {}\n", instr.strategy.as_str()));
    for command in &instr.test_commands {
        out.push_str(&format!("- test-command: {command}\n"));
    }
    if let Some(policy) = &instr.conflict_policy {
        out.push_str(&format!("- conflict-policy: {policy}\n"));
    }
    out.push_str(&format!(
        "\n> Recorded by the board landing job ({provenance}).\n"
    ));
    for line in &instr.evidence {
        out.push_str(&format!("> {line}\n"));
    }
    out
}

/// Create/update the local landing file in the main checkout only.
/// Returns the path written. Callers invoke this after the landing
/// fast-forward (or at user-choice time, before spawning), so the
/// write can never block landing: an untracked/dirty local file in
/// main does not overlap the landed commits.
fn persist_local_landing(
    main_dir: &str,
    instr: &LandingInstructions,
    provenance: &str,
) -> Result<PathBuf, String> {
    let path = local_landing_path(main_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
    }
    std::fs::write(&path, render_local_landing(instr, provenance))
        .map_err(|err| format!("could not write {}: {err}", path.display()))?;
    Ok(path)
}

/// After a successful landing that used an inferred plan, record the
/// plan in the main checkout's local landing file so the next
/// approval is deterministic. Best-effort: landing has already
/// succeeded, so a write failure is logged as a step, never fatal.
/// No-op for structured (local/AGENTS.md) plans, which are already
/// recorded where the board reads them.
fn persist_inferred_local_landing(
    main_dir: &str,
    instr: &LandingInstructions,
    card_id: &str,
    steps: &mut Vec<String>,
) {
    if instr.origin != LandingOrigin::Inferred {
        return;
    }
    let provenance = format!(
        "inferred from {} for ticket {} at {}",
        instr.source_path,
        card_id8(card_id),
        Utc::now().to_rfc3339()
    );
    match persist_local_landing(main_dir, instr, &provenance) {
        Ok(path) => steps.push(format!(
            "persist-local-landing: wrote inferred plan to {} (main checkout only, not committed, not in the ticket worktree)",
            path.display()
        )),
        Err(err) => {
            tracing::error!("landing: could not persist local landing file: {err}");
            steps.push(format!(
                "persist-local-landing: could not write the local landing file ({err}); the inferred plan above still applies to this landing"
            ));
        }
    }
}

/// The "steps followed" block appended to every landing outcome
/// comment, so a card always shows which landing instructions were
/// used and which steps ran (and, on failure, how far it got).
fn landing_steps_block(steps: &[String], instructions: Option<&LandingInstructions>) -> String {
    if steps.is_empty() {
        return match instructions {
            Some(instr) => format!(
                "\nLanding instructions (source: {}): {}",
                instr.source_path,
                instr.describe()
            ),
            None => String::new(),
        };
    }
    let source = match instructions {
        Some(instr) => format!(" (source: {})", instr.source_path),
        None => String::new(),
    };
    format!(
        "\nLanding steps followed{source}:\n- {}",
        steps.join("\n- ")
    )
}

fn landing_failure_body(
    step: &str,
    detail: &str,
    remedy: &str,
    steps: &[String],
    instructions: Option<&LandingInstructions>,
) -> String {
    format!(
        "Landing failed at step {step}: {detail} Remedy: {remedy}{}",
        landing_steps_block(steps, instructions)
    )
}

#[allow(clippy::too_many_arguments)]
async fn fail_landing_step(
    state: &AppState,
    card_id: &str,
    project_id: &str,
    step: &str,
    detail: &str,
    remedy: &str,
    steps: &[String],
    instructions: Option<&LandingInstructions>,
) {
    let body = landing_failure_body(step, detail, remedy, steps, instructions);
    fail_landing(state, card_id, project_id, &body).await;
}

fn landing_success_body(
    first_line: &str,
    steps: &[String],
    instructions: &LandingInstructions,
) -> String {
    format!(
        "{first_line}{}",
        landing_steps_block(steps, Some(instructions))
    )
}

/// Landing could not confidently determine how to land: ask the
/// user instead of guessing. Posts the question (with the evidence
/// found) as a card comment, leaves the card in Review with
/// `landing_status="needs-input"`, and touches nothing in main.
#[allow(clippy::too_many_arguments)]
async fn needs_input_landing(
    state: &AppState,
    card_id: &str,
    project_id: &str,
    main_dir: &str,
    reason: &str,
    evidence: &[String],
    source_path: Option<&str>,
) {
    let local = local_landing_path(main_dir);
    let evidence_block = if evidence.is_empty() {
        "none found".to_owned()
    } else {
        evidence
            .iter()
            .map(|line| format!("- {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let source_line = source_path
        .map(|s| format!("- source checked: {s}\n"))
        .unwrap_or_default();
    let body = format!(
        "Landing needs your decision at step discover-landing-instructions: {reason}\n\n\
         What the board found:\n{source_line}- evidence:\n{evidence_block}\n\n\
         Options: land with `strategy: merge`, `strategy: squash` or \
         `strategy: rebase-ff` running your `test-command:` gate(s), land \
         `mark-done-only` (approval alone: no merge and no tests), or \
         cancel landing.\n\
         Remedy: answer with the landing choice in the card drawer, or \
         POST /api/cards/{card_id}/landing-choice with \
         {{\"strategy\":\"merge|squash|rebase-ff|mark-done-only\",\
         \"test_commands\":[\"<command to run>\"]}} (or {{\"cancel\":true}} to \
         cancel) — your choice is saved to {local} in the main checkout \
         so future approvals are deterministic; or write {local} by hand \
         with `- strategy: ...` and `- test-command: ...` lines and \
         approve again. Nothing was merged and main was not touched; \
         the card stays in Review.",
        local = local.display()
    );
    // Comment before flipping the status, like fail_landing. Identical
    // needs-input evidence for the same card/generation is posted
    // once: a repeated Approve with unchanged guidance deterministically
    // re-derives the same body, and must not spam duplicate outcome
    // comments (MODV-4 loop). Landing comments are not sent to the
    // agent — this is a human decision prompt.
    if !needs_input_already_posted(&state.pool, card_id, &body).await {
        post_landing_outcome_comment(&state.pool, card_id, &body).await;
    }
    let now = Utc::now().to_rfc3339();
    if let Err(err) = sqlx::query(
        "UPDATE cards SET landing_status = 'needs-input', updated_at = ? WHERE id = ?",
    )
    .bind(&now)
    .bind(card_id)
    .execute(&state.pool)
    .await
    {
        tracing::error!("landing: failed to mark card {card_id} needs-input: {err}");
    }
    publish_board_changed(state, project_id, Some(card_id));
}

async fn fail_landing(state: &AppState, card_id: &str, project_id: &str, body: &str) {
    // Post the comment before flipping the status so observers polling
    // `landing_status` never see "failed" before the explanation exists.
    // Landing outcome comments are not sent to the agent (see
    // `post_landing_outcome_comment`).
    post_landing_outcome_comment(&state.pool, card_id, body).await;
    let now = Utc::now().to_rfc3339();
    if let Err(err) =
        sqlx::query("UPDATE cards SET landing_status = 'failed', updated_at = ? WHERE id = ?")
            .bind(&now)
            .bind(card_id)
            .execute(&state.pool)
            .await
    {
        tracing::error!("landing: failed to mark card {card_id} failed: {err}");
    }
    publish_board_changed(state, project_id, Some(card_id));
}

/// Best-effort removal of the isolated landing worktree: unregister it
/// with git, fall back to deleting the directory, then prune stale
/// worktree registrations.
async fn cleanup_landing_worktree(main_dir: &str, landing_dir: &str) {
    let _ = run_git(main_dir, &["worktree", "remove", "--force", landing_dir]).await;
    let path = Path::new(landing_dir);
    if path.exists() {
        let _ = std::fs::remove_dir_all(path);
    }
    let _ = run_git(main_dir, &["worktree", "prune"]).await;
}

/// Timeout for the per-project freeform pre-landing command hook.
const PRE_LANDING_COMMAND_TIMEOUT_SECS: u64 = 120;
/// How much of a hook command's combined output tail is kept for the
/// card outcome comment.
const PRE_LANDING_OUTPUT_TAIL_CHARS: usize = 2000;

fn output_tail(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    text.chars().skip(total - max_chars).collect()
}

struct PreLandingCommandOutcome {
    /// Human-readable exit status, e.g. `exit status: 3`, or
    /// `timed out after 120 second(s)`.
    status: String,
    success: bool,
    timed_out: bool,
    output_tail: String,
}

/// Run the configured pre-landing hook via `sh -c` in the main
/// checkout, capturing combined stdout+stderr. The child is killed on
/// timeout (`kill_on_drop`), so a hanging hook cannot wedge the
/// serialized landing lock forever.
async fn run_pre_landing_command(
    main_dir: &str,
    command: &str,
    timeout: std::time::Duration,
) -> Result<PreLandingCommandOutcome, std::io::Error> {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(main_dir)
        .kill_on_drop(true);
    let child = cmd.spawn()?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            Ok(PreLandingCommandOutcome {
                status: output.status.to_string(),
                success: output.status.success(),
                timed_out: false,
                output_tail: output_tail(combined.trim(), PRE_LANDING_OUTPUT_TAIL_CHARS),
            })
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Ok(PreLandingCommandOutcome {
            status: format!("timed out after {} second(s)", timeout.as_secs()),
            success: false,
            timed_out: true,
            output_tail: String::new(),
        }),
    }
}

async fn run_landing(state: AppState, card_id: String) {
    let _guard = state.landing_lock.lock().await;

    let row = match fetch_card_row(&state.pool, &card_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            tracing::error!("landing: card {card_id} not found");
            return;
        }
        Err(err) => {
            tracing::error!("landing: failed to load card {card_id}: {err}");
            return;
        }
    };
    let project_id: String = row.try_get("project_id").unwrap_or_default();
    let title: String = row.try_get("title").unwrap_or_default();
    let worktree_dir: Option<String> = row
        .try_get::<Option<String>, _>("worktree_dir")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    if project_id.is_empty() {
        tracing::error!("landing: card {card_id} has no project_id");
        return;
    }

    let main_dir =
        match sqlx::query_scalar::<_, String>("SELECT directory FROM projects WHERE id = ?")
            .bind(&project_id)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(Some(dir)) => dir,
            Ok(None) => {
                fail_landing(
                    &state,
                    &card_id,
                    &project_id,
                    "Landing failed: project not found",
                )
                .await;
                return;
            }
            Err(err) => {
                fail_landing(
                    &state,
                    &card_id,
                    &project_id,
                    &format!("Landing failed: could not load project: {err}"),
                )
                .await;
                return;
            }
        };

    let Some(worktree) = worktree_dir else {
        fail_landing(
            &state,
            &card_id,
            &project_id,
            "Landing failed: worktree missing (card has no worktree_dir)",
        )
        .await;
        return;
    };
    if !Path::new(&worktree).exists() {
        fail_landing(
            &state,
            &card_id,
            &project_id,
            "Landing failed: worktree missing (worktree directory does not exist)",
        )
        .await;
        return;
    }

    // First-run landing setup: the first approval in a project with
    // no explicitly configured landing plan/settings and no recorded
    // acknowledgement surfaces a clear setup prompt (as a landing
    // outcome comment, never sent to the agent) and persists the
    // acknowledgement while proceeding with the discovered defaults,
    // so approval is never silently stuck and later approvals do not
    // re-prompt. Settings themselves remain editable via the project
    // settings API/UI and coordinator actions.
    let mut project_settings = fetch_project_settings(&state.pool, &project_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let explicitly_configured = project_settings.landing.is_plan_configured()
        || explicit_landing_plan_present(&main_dir, Some(&worktree));
    if !project_settings.acknowledged && !explicitly_configured {
        let discovery_preview = discover_landing(&main_dir, &worktree, &project_settings);
        let body = landing_setup_prompt_body(&project_id, &discovery_preview, &project_settings);
        post_landing_outcome_comment(&state.pool, &card_id, &body).await;
        let mut acknowledged_settings = project_settings.clone();
        acknowledged_settings.acknowledged = true;
        acknowledged_settings.workflow_acknowledged = true;
        acknowledged_settings.workflow_prompted = true;
        match save_project_settings(&state.pool, &project_id, &acknowledged_settings).await {
            Ok(()) => project_settings = acknowledged_settings,
            Err(err) => {
                tracing::error!(
                    "landing: failed to persist landing setup acknowledgement for project {project_id}: {err}"
                );
            }
        }
    }

    // Landing follows the discovered plan (see `discover_landing`
    // for the precedence: saved project landing settings, then local
    // `.opencode/landing.md` in main, then the structured AGENTS.md
    // section, then an inferred plan). The human Approve click and the
    // serialized `landing_lock` above still gate everything; the plan
    // only decides *how* an approved card lands. When nothing is
    // confident, ask the user (needs-input) rather than guessing.
    let mut steps: Vec<String> = Vec::new();
    let instructions = match discover_landing(&main_dir, &worktree, &project_settings) {
        LandingDiscovery::Ready(instructions) => {
            match instructions.origin {
                LandingOrigin::ProjectConfig => steps.push(format!(
                    "discover-landing-instructions: project landing settings ({})",
                    instructions.describe()
                )),
                LandingOrigin::AgentsMd => steps.push(format!(
                    "discover-landing-instructions: AGENTS.md landing section at {} ({})",
                    instructions.source_path,
                    instructions.describe()
                )),
                LandingOrigin::LocalConfig => steps.push(format!(
                    "discover-landing-instructions: local landing config at {} ({})",
                    instructions.source_path,
                    instructions.describe()
                )),
                LandingOrigin::Inferred => {
                    steps.push(format!(
                        "discover-landing-instructions: inferred landing plan from {} ({})",
                        instructions.source_path,
                        instructions.describe()
                    ));
                    if !instructions.evidence.is_empty() {
                        steps.push(format!(
                            "inferred-from: {}",
                            instructions.evidence.join(" | ")
                        ));
                    }
                }
            }
            instructions
        }
        LandingDiscovery::NeedsInput {
            reason,
            evidence,
            source_path,
        } => {
            needs_input_landing(
                &state,
                &card_id,
                &project_id,
                &main_dir,
                &reason,
                &evidence,
                source_path.as_deref(),
            )
            .await;
            return;
        }
    };

    // Per-project freeform pre-landing hook (`landing.pre_landing_command`
    // in `projects.settings_json`, human/coordinator-editable board
    // storage — never a ticket worktree or card-scoped token): run via
    // `sh -c` in the MAIN checkout after discovery and BEFORE any
    // landing preflight, so prep such as `git pull --ff-only` updates
    // the base main HEAD this landing then uses. It runs for every
    // executing strategy incl. `mark-done-only` (approval prep; the
    // "main HEAD unchanged" success line is relative to the post-hook
    // HEAD). Cards with no worktree never start this job (immediate
    // Done in `approve_card`), so the hook is skipped for them. Empty
    // (the default) preserves the previous behaviour exactly. A
    // non-zero exit, spawn failure or timeout aborts landing before
    // anything is merged: the card stays in Review `failed` and the
    // landing is safely retryable.
    let pre_landing_command = project_settings.landing.pre_landing_command.trim().to_owned();
    if !pre_landing_command.is_empty() {
        let hook_timeout =
            std::time::Duration::from_secs(PRE_LANDING_COMMAND_TIMEOUT_SECS);
        match run_pre_landing_command(&main_dir, &pre_landing_command, hook_timeout).await {
            Ok(outcome) if outcome.success => {
                let tail = if outcome.output_tail.is_empty() {
                    String::new()
                } else {
                    format!("; output tail: {}", outcome.output_tail)
                };
                steps.push(format!(
                    "pre-landing-command: `landing.pre_landing_command` `{pre_landing_command}` \
                     passed in main checkout ({}){tail}",
                    outcome.status
                ));
            }
            Ok(outcome) => {
                let tail = if outcome.output_tail.is_empty() {
                    String::new()
                } else {
                    format!("; output tail: {}", outcome.output_tail)
                };
                let detail = if outcome.timed_out {
                    format!(
                        "pre-landing command `landing.pre_landing_command` `{pre_landing_command}` \
                         did not finish in the main checkout ({}){tail}",
                        outcome.status
                    )
                } else {
                    format!(
                        "pre-landing command `landing.pre_landing_command` `{pre_landing_command}` \
                         failed in the main checkout ({}){tail}",
                        outcome.status
                    )
                };
                fail_landing_step(
                    &state,
                    &card_id,
                    &project_id,
                    "pre-landing-command",
                    &detail,
                    "fix the command configured as `landing.pre_landing_command` in the \
                     project settings (or clear it), make sure it succeeds in the main \
                     checkout within the timeout, then approve again; landing is safely \
                     retryable and nothing was merged",
                    &steps,
                    Some(&instructions),
                )
                .await;
                return;
            }
            Err(err) => {
                fail_landing_step(
                    &state,
                    &card_id,
                    &project_id,
                    "pre-landing-command",
                    &format!(
                        "pre-landing command `landing.pre_landing_command` \
                         `{pre_landing_command}` could not run in the main checkout: {err}"
                    ),
                    "check the command configured as `landing.pre_landing_command` in the \
                     project settings is runnable with `sh -c` in the main checkout (or \
                     clear it), then approve again; landing is safely retryable and \
                     nothing was merged",
                    &steps,
                    Some(&instructions),
                )
                .await;
                return;
            }
        }
    }

    // Preflight: the ticket worktree must be clean. Staged but
    // uncommitted work (OPENCO-31) has no commit for the ticket
    // branch to land — fail naming the files instead of letting the
    // branch-creation/merge steps fail opaquely further down.
    let (ok, out) = run_git(&worktree, &["status", "--porcelain"]).await;
    if !ok {
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "preflight-ticket-worktree",
            &format!("could not determine ticket worktree status: {}", out.trim()),
            "check that the ticket worktree exists and is still a git worktree, \
             then approve again",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    if !out.trim().is_empty() {
        let files: Vec<String> = out
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let path = line.get(3..).unwrap_or(line).trim();
                match path.rsplit_once(" -> ") {
                    Some((_, renamed)) => renamed.trim().to_owned(),
                    None => path.to_owned(),
                }
            })
            .collect();
        if instructions.require_clean_worktree {
            fail_landing_step(
                &state,
                &card_id,
                &project_id,
                "preflight-ticket-worktree",
                &format!(
                    "ticket worktree is dirty with uncommitted or staged changes: {}",
                    files.join(", ")
                ),
                "commit all work on the ticket branch in the ticket worktree and \
                 leave the worktree clean before finishing (agents must commit \
                 before review — see the AGENTS.md `## Landing` section), then \
                 approve again; landing is safely retryable and nothing was merged",
                &steps,
                Some(&instructions),
            )
            .await;
            return;
        }
        steps.push(format!(
            "preflight-ticket-worktree: dirty worktree allowed by project landing settings \
             (require_clean_worktree=false): {}",
            files.join(", ")
        ));
    } else {
        steps.push("preflight-ticket-worktree: ticket worktree is clean".to_owned());
    }

    // Ticket branch: current worktree branch, or force-create
    // `board/<cardid8>` at the detached worktree HEAD.
    let (ok, out) = run_git(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]).await;
    if !ok {
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "ticket-branch",
            &format!("could not determine worktree branch: {}", out.trim()),
            "check that the ticket worktree is still a git worktree, then approve again",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    let current = out.trim().to_owned();
    let branch = if current == "HEAD" || current.is_empty() {
        let desired = format!("board/{}", card_id8(&card_id));
        let (ok, out) = run_git(&worktree, &["checkout", "-B", &desired]).await;
        if !ok {
            fail_landing_step(
                &state,
                &card_id,
                &project_id,
                "ticket-branch",
                &format!("could not create ticket branch {desired}: {}", out.trim()),
                "check the ticket worktree state, then approve again",
                &steps,
                Some(&instructions),
            )
            .await;
            return;
        }
        desired
    } else {
        current
    };
    steps.push(format!("ticket-branch: {branch}"));
    let now = Utc::now().to_rfc3339();
    if let Err(err) =
        sqlx::query("UPDATE cards SET landing_branch = ?, updated_at = ? WHERE id = ?")
            .bind(&branch)
            .bind(&now)
            .bind(&card_id)
            .execute(&state.pool)
            .await
    {
        tracing::error!("landing: failed to store landing_branch for {card_id}: {err}");
    }

    // Main checkout must be on a branch (not detached). Its working
    // tree may routinely be dirty with UNRELATED uncommitted work, so
    // there is deliberately no blanket dirty check here: the merge and
    // tests run in an isolated landing worktree, and git itself refuses
    // the final fast-forward if dirty files in main would be overwritten.
    let (ok, out) = run_git(&main_dir, &["rev-parse", "--abbrev-ref", "HEAD"]).await;
    if !ok {
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "preflight-main-checkout",
            &format!("could not determine main checkout branch: {}", out.trim()),
            "check the main checkout exists and is a git checkout, then approve again",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    let main_branch = out.trim().to_owned();
    if main_branch == "HEAD" || main_branch.is_empty() {
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "preflight-main-checkout",
            "main checkout is detached (main checkout must be on a branch)",
            "put the main checkout back on its branch, then approve again; \
             landing is safely retryable",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }

    let (ok, out) = run_git(&main_dir, &["rev-parse", "HEAD"]).await;
    if !ok {
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "preflight-main-checkout",
            &format!("could not read main HEAD: {}", out.trim()),
            "check the main checkout is a valid git checkout, then approve again",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    let main_head0 = out.trim().to_owned();
    if main_head0.is_empty() {
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "preflight-main-checkout",
            "could not read main HEAD: empty",
            "check the main checkout is a valid git checkout, then approve again",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    steps.push(format!(
        "preflight-main-checkout: main checkout is on branch {main_branch} at {}",
        short_commit_hash(&main_head0)
    ));

    // AGENTS.md `strategy: mark-done-only`: approval alone is the
    // landing — no merge, no fast-forward, and no test commands run
    // (any listed are reported as skipped, never silently dropped).
    if instructions.strategy == LandingStrategy::MarkDoneOnly {
        steps.push(
            "strategy: mark-done-only — no merge, no fast-forward, \
             no test commands run"
                .to_owned(),
        );
        if !instructions.test_commands.is_empty() {
            steps.push(format!(
                "test-command(s) listed in the landing instructions are skipped for mark-done-only: {}",
                instructions
                    .test_commands
                    .iter()
                    .map(|c| format!("`{c}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let (ok, out) = run_git(&worktree, &["rev-parse", "HEAD"]).await;
        let ticket_head = if ok && !out.trim().is_empty() {
            Some(out.trim().to_owned())
        } else {
            None
        };
        let done_id = match list_id_for_kind(&state.pool, &project_id, "done").await {
            Ok(Some(id)) => id,
            Ok(None) => {
                fail_landing_step(
                    &state,
                    &card_id,
                    &project_id,
                    "move-to-done",
                    "done list missing",
                    "restore the board lists for this project, then approve again",
                    &steps,
                    Some(&instructions),
                )
                .await;
                return;
            }
            Err(err) => {
                tracing::error!("landing: failed to find done list for {card_id}: {err:?}");
                fail_landing_step(
                    &state,
                    &card_id,
                    &project_id,
                    "move-to-done",
                    "done list missing",
                    "restore the board lists for this project, then approve again",
                    &steps,
                    Some(&instructions),
                )
                .await;
                return;
            }
        };
        let now = Utc::now().to_rfc3339();
        if let Err(err) = sqlx::query(
            "UPDATE cards SET list_id = ?, landing_branch = ?, landing_commit = ?, \
             permission_pending = 0, permission_request_id = NULL, updated_at = ? \
             WHERE id = ?",
        )
        .bind(&done_id)
        .bind(&branch)
        .bind(&ticket_head)
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        {
            tracing::error!("landing: failed to move card {card_id} to done: {err}");
            fail_landing_step(
                &state,
                &card_id,
                &project_id,
                "move-to-done",
                "could not move marked-done card to done",
                "approve again once the board database is writable",
                &steps,
                Some(&instructions),
            )
            .await;
            return;
        }
        revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
        persist_inferred_local_landing(&main_dir, &instructions, &card_id, &mut steps);
        let first_line = match &ticket_head {
            Some(head) => format!(
                "Landed {branch} as {} ({head}): marked done only per {} \
                 landing strategy for ticket {}; main HEAD unchanged at {}.",
                short_commit_hash(head),
                instructions.origin.describe(),
                card_id8(&card_id),
                short_commit_hash(&main_head0)
            ),
            None => format!(
                "Landed {branch}: marked done only per {} landing strategy \
                 for ticket {}; main HEAD unchanged at {}.",
                instructions.origin.describe(),
                card_id8(&card_id),
                short_commit_hash(&main_head0)
            ),
        };
        post_landing_outcome_comment(
            &state.pool,
            &card_id,
            &landing_success_body(&first_line, &steps, &instructions),
        )
        .await;
        let now = Utc::now().to_rfc3339();
        if let Err(err) =
            sqlx::query("UPDATE cards SET landing_status = 'landed', updated_at = ? WHERE id = ?")
                .bind(&now)
                .bind(&card_id)
                .execute(&state.pool)
                .await
        {
            tracing::error!("landing: failed to mark card {card_id} landed: {err}");
        }
        publish_board_changed(&state, &project_id, Some(&card_id));
        return;
    }

    // Preflight: the ticket branch must actually have commits to
    // land. A branch whose HEAD equals its merge-base with main has
    // nothing to merge (the OPENCO-31 shape once the worktree is
    // clean) — say so, with the remedy, instead of failing later at
    // the merge commit. Stale bases are fine: merging as-is (no
    // automatic rebase) is this project's documented behaviour,
    // with conflicts surfaced at the merge step below.
    let (ok, out) = run_git(&main_dir, &["merge-base", &main_head0, &branch]).await;
    if !ok || out.trim().is_empty() {
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "preflight-ticket-branch",
            &format!(
                "could not determine the merge-base of {branch} and main HEAD {}: {}",
                short_commit_hash(&main_head0),
                out.trim()
            ),
            "check the ticket branch still exists in the main repository, \
             then approve again",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    let merge_base = out.trim().to_owned();
    let ahead_arg = format!("{merge_base}..{branch}");
    let (ok, out) = run_git(&main_dir, &["rev-list", "--count", &ahead_arg]).await;
    if !ok {
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "preflight-ticket-branch",
            &format!(
                "could not count commits on {branch} ahead of its merge-base: {}",
                out.trim()
            ),
            "check the ticket branch still exists in the main repository, \
             then approve again",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    let ahead: i64 = out.trim().parse().unwrap_or(0);
    if ahead == 0 && instructions.require_commits_ahead {
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "preflight-ticket-branch",
            &format!(
                "ticket branch {branch} has no commits ahead of merge-base {} \
                 (branch HEAD equals its merge-base, so there is nothing to merge)",
                short_commit_hash(&merge_base)
            ),
            "commit the work on the ticket branch in the ticket worktree \
             (staged or uncommitted worktree changes cannot be landed), \
             then approve again; landing is safely retryable",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    if ahead == 0 {
        steps.push(format!(
            "preflight-ticket-branch: {branch} has no commits ahead of merge-base {} \
             (allowed by project landing settings require_commits_ahead=false)",
            short_commit_hash(&merge_base)
        ));
    } else {
        steps.push(format!(
            "preflight-ticket-branch: {branch} is {ahead} commit(s) ahead of merge-base {}",
            short_commit_hash(&merge_base)
        ));
    }

    // The test gate comes from AGENTS.md. Only a landing section
    // that lists no test-command at all falls back to the board's
    // `LANDING_TEST_COMMAND` — and that fallback is logged as a
    // step, never applied silently.
    let effective_test_commands: Vec<String> = if !instructions.test_commands.is_empty() {
        steps.push(format!(
            "test-gate: running landing test-command(s) {} (board \
             LANDING_TEST_COMMAND ignored)",
            instructions
                .test_commands
                .iter()
                .map(|c| format!("`{c}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        instructions.test_commands.clone()
    } else {
        steps.push(format!(
            "test-gate: no test-command listed in the landing \
             instructions; using board LANDING_TEST_COMMAND fallback `{}`",
            state.landing_test_command
        ));
        vec![state.landing_test_command.clone()]
    };

    // Isolated landing worktree, sibling of the main checkout:
    // `<parent_of_main>/.board-landings/<main_basename>-<cardid8>`.
    let id8 = card_id8(&card_id);
    let main_path = Path::new(&main_dir);
    let (landing_parent, main_basename) = match (main_path.parent(), main_path.file_name()) {
        (Some(parent), Some(basename)) => (
            parent.to_path_buf(),
            basename.to_string_lossy().into_owned(),
        ),
        _ => {
            fail_landing_step(
                &state,
                &card_id,
                &project_id,
                "create-landing-worktree",
                "could not derive landing worktree path from main checkout",
                "check the main checkout path, then approve again",
                &steps,
                Some(&instructions),
            )
            .await;
            return;
        }
    };
    let landing_dir_path = landing_parent
        .join(".board-landings")
        .join(format!("{main_basename}-{id8}"));
    let landing_dir = landing_dir_path.display().to_string();

    // Clean up a stale landing worktree/dir from a previous attempt.
    if landing_dir_path.exists() {
        cleanup_landing_worktree(&main_dir, &landing_dir).await;
    }
    if let Some(parent) = landing_dir_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let (ok, out) = run_git(
        &main_dir,
        &["worktree", "add", "--detach", &landing_dir, &main_head0],
    )
    .await;
    if !ok {
        cleanup_landing_worktree(&main_dir, &landing_dir).await;
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "create-landing-worktree",
            &format!("could not create isolated landing worktree: {}", out.trim()),
            "remove any stale landing worktree next to the main checkout, \
             then approve again; landing is safely retryable",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }

    // Apply the ticket branch in the landing worktree so the test
    // gate can run without touching main. `merge` stages a merge
    // commit; `squash` stages one squashed commit; `rebase-ff`
    // rebases the ticket commits (detached, so the ticket branch ref
    // in the ticket worktree does not move) onto main HEAD — the
    // rebased HEAD then fast-forwards main with linear history.
    let (ok, out) = if instructions.strategy == LandingStrategy::Squash {
        steps.push(format!(
            "merge: git merge --squash --no-commit {branch} in isolated landing worktree"
        ));
        run_git(&landing_dir, &["merge", "--squash", "--no-commit", &branch]).await
    } else if instructions.strategy == LandingStrategy::RebaseFastForward {
        steps.push(format!(
            "rebase: git rebase {} {branch} in isolated landing worktree (detached; linear history, no merge commit)",
            short_commit_hash(&main_head0)
        ));
        let (checkout_ok, checkout_out) =
            run_git(&landing_dir, &["checkout", "--detach", &branch]).await;
        if checkout_ok {
            run_git(&landing_dir, &["rebase", &main_head0]).await
        } else {
            (false, checkout_out)
        }
    } else {
        steps.push(format!(
            "merge: git merge --no-ff --no-commit {branch} in isolated landing worktree"
        ));
        run_git(&landing_dir, &["merge", "--no-ff", "--no-commit", &branch]).await
    };
    if !ok {
        // Name the conflicted files and the project's own conflict
        // policy (OPENCO-33: a trivial additive conflict should be
        // resolvable from the card comment, not an opaque abort).
        let (conflict_ok, conflict_out) =
            run_git(&landing_dir, &["diff", "--name-only", "--diff-filter=U"]).await;
        let conflicted_files = if conflict_ok {
            conflict_out
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            String::new()
        };
        let _ = run_git(&landing_dir, &["merge", "--abort"]).await;
        let _ = run_git(&landing_dir, &["rebase", "--abort"]).await;
        cleanup_landing_worktree(&main_dir, &landing_dir).await;
        let policy_text = instructions.conflict_policy.clone().unwrap_or_else(|| {
            "no conflict-policy listed in the landing instructions (default hint: for additive \
             changes such as CSS prefer a union/keep-both resolution when safe)"
                .to_owned()
        });
        let files_text = if conflicted_files.is_empty() {
            out.trim().to_owned()
        } else {
            conflicted_files
        };
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "merge",
            &format!(
                "landing conflict while applying {branch} ({}) in the isolated \
                 landing worktree; conflicted file(s): {files_text}; \
                 conflict-policy: {policy_text}; aborted. {}",
                instructions.strategy.as_str(),
                out.trim()
            ),
            "resolve the conflict per the landing conflict policy — fix it \
             on the ticket branch and approve again, or land the resolution \
             by hand and correct the pill with mark_landed; landing is \
             safely retryable and main was not touched",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }

    // Gate on the AGENTS.md test command(s), in order, in the landing
    // worktree. Each command that runs is a logged step.
    for command in &effective_test_commands {
        let test_output = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&landing_dir)
            .output()
            .await;
        match test_output {
            Ok(output) if output.status.success() => {
                steps.push(format!("test: `{command}` passed"));
            }
            Ok(output) => {
                let _ = run_git(&landing_dir, &["merge", "--abort"]).await;
                cleanup_landing_worktree(&main_dir, &landing_dir).await;
                let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
                combined.push_str(&String::from_utf8_lossy(&output.stderr));
                let snippet: String = combined.chars().take(2000).collect();
                fail_landing_step(
                    &state,
                    &card_id,
                    &project_id,
                    "test",
                    &format!(
                        "landing test command failed: `{command}` (test exit {}): {}",
                        output.status,
                        snippet.trim()
                    ),
                    "fix the failure on the ticket branch so the AGENTS.md \
                     test-command passes in the landing worktree, then \
                     approve again; main was not touched",
                    &steps,
                    Some(&instructions),
                )
                .await;
                return;
            }
            Err(err) => {
                let _ = run_git(&landing_dir, &["merge", "--abort"]).await;
                cleanup_landing_worktree(&main_dir, &landing_dir).await;
                fail_landing_step(
                    &state,
                    &card_id,
                    &project_id,
                    "test",
                    &format!("landing test command could not run: `{command}` (test): {err}"),
                    "check the AGENTS.md test-command is runnable with `sh -c`, \
                     then approve again; main was not touched",
                    &steps,
                    Some(&instructions),
                )
                .await;
                return;
            }
        }
    }

    // Complete the merge (or the squashed commit) in the landing
    // worktree. For rebase-ff the rebase already produced the commits
    // to land — no new commit is created.
    let message = if instructions.strategy == LandingStrategy::Squash {
        format!("land ticket {} '{}' (squash of {branch})", id8, title)
    } else {
        format!("merge: land ticket {} '{}'", id8, title)
    };
    if instructions.strategy != LandingStrategy::RebaseFastForward {
        let (ok, out) = run_git(&landing_dir, &["commit", "-m", &message]).await;
        if !ok {
            let _ = run_git(&landing_dir, &["merge", "--abort"]).await;
            cleanup_landing_worktree(&main_dir, &landing_dir).await;
            fail_landing_step(
                &state,
                &card_id,
                &project_id,
                "commit",
                &format!(
                    "could not complete the landing commit (merge commit): {}",
                    out.trim()
                ),
                "approve again; landing is safely retryable and main was not touched",
                &steps,
                Some(&instructions),
            )
            .await;
            return;
        }
    }

    let (ok, out) = run_git(&landing_dir, &["rev-parse", "HEAD"]).await;
    if !ok {
        cleanup_landing_worktree(&main_dir, &landing_dir).await;
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "commit",
            &format!("could not read landing commit: {}", out.trim()),
            "approve again; landing is safely retryable and main was not touched",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    let landing_commit = out.trim().to_owned();
    let short_hash = short_commit_hash(&landing_commit);
    if instructions.strategy == LandingStrategy::RebaseFastForward {
        steps.push(format!(
            "commit: rebased ticket commits -> {short_hash} in isolated landing worktree (no merge commit created)"
        ));
    } else {
        steps.push(format!(
            "commit: `{message}` -> {short_hash} in isolated landing worktree"
        ));
    }

    // Fast-forward main, but only if it has not moved since landing
    // started. Git itself protects dirty overlapping files here;
    // unrelated dirty files in main are preserved untouched.
    let (ok, out) = run_git(&main_dir, &["rev-parse", "HEAD"]).await;
    let current_main_head = if ok {
        out.trim().to_owned()
    } else {
        String::new()
    };
    if !ok || current_main_head != main_head0 {
        cleanup_landing_worktree(&main_dir, &landing_dir).await;
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "fast-forward-main",
            &format!(
                "main moved since landing started (main HEAD is {}, \
                 expected {}); refusing to fast-forward. {}",
                if current_main_head.is_empty() {
                    out.trim()
                } else {
                    &current_main_head
                },
                main_head0,
                if ok { "" } else { out.trim() }
            ),
            "approve again so landing retries against the new main HEAD; \
             landing is safely retryable",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }

    let (ok, out) = run_git(&main_dir, &["merge", "--ff-only", &landing_commit]).await;
    if !ok {
        cleanup_landing_worktree(&main_dir, &landing_dir).await;
        fail_landing_step(
            &state,
            &card_id,
            &project_id,
            "fast-forward-main",
            &format!(
                "main checkout is dirty or files would be overwritten \
                 by the landing fast-forward (dirty overlapping work); \
                 refusing to land. {}",
                out.trim()
            ),
            "clear or commit the overlapping dirty files in the main \
             checkout, then approve again (unrelated dirty files in main \
             do not block landing)",
            &steps,
            Some(&instructions),
        )
        .await;
        return;
    }
    steps.push(format!(
        "fast-forward-main: git merge --ff-only {short_hash} in main checkout \
         ({} -> {short_hash})",
        short_commit_hash(&main_head0)
    ));

    // Main now points at the merge commit; the landing worktree is done.
    cleanup_landing_worktree(&main_dir, &landing_dir).await;

    let done_id = match list_id_for_kind(&state.pool, &project_id, "done").await {
        Ok(Some(id)) => id,
        Ok(None) => {
            fail_landing(
                &state,
                &card_id,
                &project_id,
                "Landing failed: done list missing",
            )
            .await;
            return;
        }
        Err(err) => {
            tracing::error!("landing: failed to find done list for {card_id}: {err:?}");
            fail_landing(
                &state,
                &card_id,
                &project_id,
                "Landing failed: done list missing",
            )
            .await;
            return;
        }
    };

    let now = Utc::now().to_rfc3339();
    if let Err(err) = sqlx::query(
        "UPDATE cards SET list_id = ?, landing_branch = ?, landing_commit = ?, \
         permission_pending = 0, permission_request_id = NULL, updated_at = ? \
         WHERE id = ?",
    )
    .bind(&done_id)
    .bind(&branch)
    .bind(&landing_commit)
    .bind(&now)
    .bind(&card_id)
    .execute(&state.pool)
    .await
    {
        tracing::error!("landing: failed to move card {card_id} to done: {err}");
        fail_landing(
            &state,
            &card_id,
            &project_id,
            "Landing failed: could not move landed card to done",
        )
        .await;
        return;
    }
    revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
    // Persist an inferred plan locally in main AFTER the fast-forward:
    // the write cannot block landing and is never part of the landed
    // commits. (User choices are persisted at choice time; structured
    // plans already live where the board reads them.)
    persist_inferred_local_landing(&main_dir, &instructions, &card_id, &mut steps);
    // Comment before flipping landing_status so pollers that observe
    // "landed" also observe the outcome comment.
    let commit_kind = match instructions.strategy {
        LandingStrategy::Squash => "squash commit",
        LandingStrategy::RebaseFastForward => "rebased commits fast-forwarded",
        _ => "merge commit",
    };
    let first_line = format!(
        "Landed {branch} as {short_hash} ({landing_commit}): {commit_kind} \
         for ticket {}.",
        card_id8(&card_id)
    );
    post_landing_outcome_comment(
        &state.pool,
        &card_id,
        &landing_success_body(&first_line, &steps, &instructions),
    )
    .await;
    let now = Utc::now().to_rfc3339();
    if let Err(err) =
        sqlx::query("UPDATE cards SET landing_status = 'landed', updated_at = ? WHERE id = ?")
            .bind(&now)
            .bind(&card_id)
            .execute(&state.pool)
            .await
    {
        tracing::error!("landing: failed to mark card {card_id} landed: {err}");
    }
    publish_board_changed(&state, &project_id, Some(&card_id));
}

/// Start the normal serialized landing job for a card in Review. Shared by
/// the human Approve endpoint and AI-review auto-approval: both paths run
/// exactly the same preflight/discovered-plan/test-gate landing job (the
/// reviewer never merges directly or bypasses landing policy).
async fn start_landing_for_review_card(
    state: &AppState,
    card_id: &str,
) -> Result<(StatusCode, Value), (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let project_id: String = row.get("project_id");
    let list_id: String = row.get("list_id");
    if card_list_kind(&state.pool, &list_id).await?.as_deref() != Some("review") {
        return Err(bad_request("card is not in review"));
    }
    let worktree_dir: Option<String> = row
        .try_get::<Option<String>, _>("worktree_dir")
        .ok()
        .flatten();
    let landing_status: Option<String> = row
        .try_get::<Option<String>, _>("landing_status")
        .ok()
        .flatten();
    let project_directory: Option<String> = sqlx::query_scalar::<_, String>(
        "SELECT directory FROM projects WHERE id = ?",
    )
    .bind(&project_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let project_is_git = project_directory
        .as_deref()
        .map(is_git_dir)
        .unwrap_or(false);
    let has_worktree = worktree_dir
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    if !has_worktree || !project_is_git {
        let done_id = list_id_for_kind(&state.pool, &project_id, "done")
            .await?
            .ok_or_else(|| internal_error("done list missing"))?;
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE cards SET list_id = ?, permission_pending = 0, \
             permission_request_id = NULL, updated_at = ? WHERE id = ?",
        )
            .bind(&done_id)
            .bind(&now)
            .bind(&card_id)
            .execute(&state.pool)
            .await
            .map_err(internal_error)?;
        revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
        let updated = updated_card_json(state, &card_id).await?;
        publish_board_changed(state, &project_id, Some(&card_id));
        return Ok((StatusCode::OK, updated));
    }

    if landing_status.as_deref() == Some("landing") {
        return Err(conflict("landing already in progress"));
    }
    let branch = format!("board/{}", card_id8(&card_id));
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET landing_status = 'landing', landing_branch = ?, \
         updated_at = ? WHERE id = ?",
    )
        .bind(&branch)
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    publish_board_changed(state, &project_id, Some(&card_id));
    let landing_state = state.clone();
    let landing_card_id = card_id.clone();
    tokio::spawn(async move {
        run_landing(landing_state, landing_card_id).await;
    });
    Ok((
        StatusCode::ACCEPTED,
        json!({ "status": "landing", "card_id": card_id }),
    ))
}

async fn approve_card(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<axum::response::Response, (StatusCode, Json<Value>)> {
    let (status, body) = start_landing_for_review_card(&state, &card_id).await?;
    Ok((status, Json(body)).into_response())
}

/// Answer a landing `needs-input` prompt: persist the user's choice
/// to the main checkout's local `.opencode/landing.md` (server-side,
/// never the ticket worktree, never committed as part of the branch)
/// and start landing with it; or cancel landing for this card.
///
/// Body: `{"strategy": "merge"|"squash"|"rebase-ff"|"mark-done-only",
/// "test_commands": ["..."], "conflict_policy": "..."}` (a single
/// `test_command` string also works), or `{"cancel": true}`.
/// Human cookie auth only — API tokens are not on the route allowlist
/// and are rejected here defensively as well.
async fn landing_choice_card(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<axum::response::Response, (StatusCode, Json<Value>)> {
    if user.is_api_token() {
        return Err(forbidden());
    }
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let project_id: String = row.get("project_id");
    let list_id: String = row.get("list_id");
    user.require_project_scope(&project_id)?;
    if card_list_kind(&state.pool, &list_id).await?.as_deref() != Some("review") {
        return Err(conflict("card is not in review"));
    }
    let landing_status: Option<String> = row
        .try_get::<Option<String>, _>("landing_status")
        .ok()
        .flatten();
    if landing_status.as_deref() != Some("needs-input") {
        return Err(conflict(
            "landing is not waiting for a decision (landing_status is not needs-input)",
        ));
    }

    let main_dir: String = sqlx::query_scalar("SELECT directory FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| internal_error("project not found"))?;

    // Cancel: clear the pill, stay in Review, write nothing.
    let cancel = payload.get("cancel").and_then(Value::as_bool).unwrap_or(false)
        || payload
            .get("choice")
            .and_then(Value::as_str)
            .is_some_and(|c| c.eq_ignore_ascii_case("cancel"))
        || payload
            .get("strategy")
            .and_then(Value::as_str)
            .is_some_and(|c| c.trim().eq_ignore_ascii_case("cancel"));
    if cancel {
        post_landing_outcome_comment(
            &state.pool,
            &card_id,
            "Landing cancelled by user choice: the card stays in Review and \
             nothing was merged. Approve again to retry landing discovery.",
        )
        .await;
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE cards SET landing_status = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
        publish_board_changed(&state, &project_id, Some(&card_id));
        let updated = updated_card_json(&state, &card_id).await?;
        return Ok((StatusCode::OK, Json(updated)).into_response());
    }

    let strategy_raw = payload
        .get("strategy")
        .or_else(|| payload.get("choice"))
        .or_else(|| payload.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let norm = strategy_raw
        .trim()
        .to_ascii_lowercase()
        .replace(['_', ' '], "-");
    let Some(strategy) = landing_strategy_from_name(&norm) else {
        return Err(bad_request(
            "strategy is required (merge, squash, rebase-ff or mark-done-only), or cancel:true",
        ));
    };

    let mut test_commands: Vec<String> = Vec::new();
    for key in ["test_commands", "test-commands", "tests"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(cmd) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let cmd = cmd.to_owned();
                    if !test_commands.contains(&cmd) {
                        test_commands.push(cmd);
                    }
                }
            }
        }
    }
    for key in ["test_command", "test-command", "test"] {
        if let Some(cmd) = payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let cmd = cmd.to_owned();
            if !test_commands.contains(&cmd) {
                test_commands.push(cmd);
            }
        }
    }
    let conflict_policy = payload
        .get("conflict_policy")
        .or_else(|| payload.get("conflict-policy"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let now = Utc::now().to_rfc3339();
    let mut project_settings = fetch_project_settings(&state.pool, &project_id)
        .await
        .map_err(internal_error)?
        .unwrap_or_default();
    let instr = LandingInstructions {
        source_path: local_landing_path(&main_dir).display().to_string(),
        strategy,
        test_commands: test_commands.clone(),
        conflict_policy: conflict_policy.clone(),
        require_clean_worktree: project_settings.landing.require_clean_worktree,
        require_commits_ahead: project_settings.landing.require_commits_ahead,
        origin: LandingOrigin::LocalConfig,
        evidence: vec![format!(
            "chosen by the user for ticket {} via landing-choice at {now}",
            card_id8(&card_id)
        )],
    };
    let provenance = format!(
        "chosen by the user via landing-choice for ticket {} at {now}",
        card_id8(&card_id)
    );
    let written = persist_local_landing(&main_dir, &instr, &provenance)
        .map_err(|err| internal_error(&err))?;
    // Also persist the chosen plan as per-project board settings so the
    // choice is durable in board storage (local file remains for
    // backwards compatibility and file-based tooling).
    project_settings.landing.strategy = Some(strategy);
    project_settings.landing.test_commands = test_commands;
    project_settings.landing.conflict_policy = conflict_policy;
    project_settings.acknowledged = true;
    save_project_settings(&state.pool, &project_id, &project_settings)
        .await
        .map_err(internal_error)?;
    post_landing_outcome_comment(
        &state.pool,
        &card_id,
        &format!(
            "Landing choice recorded: {} ({}). Saved to {} in the main \
             checkout for future approvals; landing now.",
            instr.describe(),
            instr.origin.describe(),
            written.display()
        ),
    )
    .await;

    let branch = format!("board/{}", card_id8(&card_id));
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET landing_status = 'landing', landing_branch = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(&branch)
    .bind(&now)
    .bind(&card_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    publish_board_changed(&state, &project_id, Some(&card_id));
    let landing_state = state.clone();
    let landing_card_id = card_id.clone();
    tokio::spawn(async move {
        run_landing(landing_state, landing_card_id).await;
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "status": "landing", "card_id": card_id })),
    )
        .into_response())
}

async fn create_card_comment(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    let card_row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(card_row) = card_row else {
        return Err(not_found());
    };
    let card_id: String = card_row.get("id");
    let project_id: String = card_row.get("project_id");
    user.require_project_scope(&project_id)?;
    let body = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if body.is_empty() {
        return Err(bad_request("body is required"));
    }
    // Token comments are attributed to the agent slug, not a user row
    // (author_id stays NULL, like Coordinator outcome comments).
    let (author_id, author_name): (Option<String>, String) =
        if let Some(scope) = &user.api_token {
            let card_agent_slug: Option<String> = card_row.get("agent_slug");
            let name = scope
                .agent_slug
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| card_agent_slug.filter(|s| !s.trim().is_empty()))
                .unwrap_or_else(|| "agent".to_owned());
            (None, name)
        } else {
            let name: String = sqlx::query_scalar("SELECT name FROM users WHERE id = ?")
                .bind(&user.id)
                .fetch_optional(&state.pool)
                .await
                .map_err(internal_error)?
                .unwrap_or_else(|| user.name.clone());
            (Some(user.id.clone()), name)
        };
    let id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO card_comments \
         (id, card_id, author_id, author_name, body, sent_to_agent, sent_at, created_at) \
         VALUES (?, ?, ?, ?, ?, 0, NULL, ?)",
    )
    .bind(&id)
    .bind(&card_id)
    .bind(&author_id)
    .bind(&author_name)
    .bind(&body)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    let row = fetch_comment_row(&state.pool, &id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(internal_error("comment disappeared after insert"));
    };
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok((StatusCode::CREATED, Json(comment_json(&row))))
}

async fn list_card_comments(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let card_row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(card_row) = card_row else {
        return Err(not_found());
    };
    let card_id: String = card_row.get("id");
    let project_id: String = card_row.get("project_id");
    user.require_project_scope(&project_id)?;
    let comments = list_comments(&state.pool, &card_id).await?;
    let values: Vec<Value> = comments.iter().map(|c| c.to_json()).collect();
    Ok(Json(Value::Array(values)))
}

async fn delete_card_comment(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath((card_id, comment_id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let card_row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(card_row) = card_row else {
        return Err(not_found());
    };
    let card_id: String = card_row.get("id");
    let project_id: String = card_row.get("project_id");
    let Some(comment) = fetch_card_comment(&state.pool, &card_id, &comment_id).await? else {
        return Err(not_found());
    };
    if comment.author_id.as_deref() != Some(user.id.as_str()) && !user.is_admin {
        return Err(forbidden());
    }
    sqlx::query("DELETE FROM card_comments WHERE id = ? AND card_id = ?")
        .bind(&comment_id)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(json!({ "status": "ok" })))
}

#[derive(Deserialize, Default)]
struct AttachmentUploadQuery {
    filename: Option<String>,
}

fn attachment_content_disposition(filename: &str) -> String {
    let ascii: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for byte in filename.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' => {
                encoded.push(byte as char)
            }
            _ => {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// Load a card (404) and enforce API-token project scope (403).
async fn attachment_card_row(
    state: &AppState,
    user: &AuthUser,
    card_id: &str,
) -> Result<sqlx::sqlite::SqliteRow, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, card_id)
        .await
        .map_err(internal_error)?
        .ok_or_else(not_found)?;
    let project_id: String = row.get("project_id");
    user.require_project_scope(&project_id)?;
    Ok(row)
}

/// Upload an image to a card (cookie user or project-scoped Bearer token).
///
/// Two body shapes are accepted: JSON
/// `{filename, content_type, data_base64}` (a `data:` URL in `data_base64`
/// also works), and a raw image body with `?filename=` (or `X-Filename`)
/// plus an image `Content-Type` header. Only magic-verified PNG/JPEG/GIF/
/// WebP up to [`MAX_ATTACHMENT_BYTES`] is stored; agent-token uploads are
/// marked sent immediately — the agent already has the bytes — while user
/// uploads stay unsent until a dispatch/follow-up prompt mentions them.
async fn upload_attachment(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Query(query): Query<AttachmentUploadQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    let card_row = attachment_card_row(&state, &user, &card_id).await?;

    let header_content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let is_json = header_content_type.contains("application/json")
        || body
            .iter()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|b| *b == b'{');

    let (raw_filename, declared_type, data): (Option<String>, String, Vec<u8>) = if is_json {
        let payload: Value = serde_json::from_slice(&body)
            .map_err(|_| bad_request("invalid JSON body"))?;
        let filename = payload_string_field(
            &payload,
            &["filename", "file_name", "name"],
        );
        let mut content_type = payload_string_field(
            &payload,
            &["content_type", "contentType", "mime_type", "mimeType"],
        )
        .unwrap_or_default();
        let data_field = payload
            .get("data_base64")
            .or_else(|| payload.get("dataBase64"))
            .or_else(|| payload.get("base64"))
            .or_else(|| payload.get("data"))
            .or_else(|| payload.get("content"))
            .and_then(Value::as_str)
            .ok_or_else(|| bad_request("data_base64 is required"))?;
        let decoded = if let Some(rest) = data_field.trim().strip_prefix("data:") {
            let (meta, encoded) = rest
                .split_once(',')
                .ok_or_else(|| bad_request("invalid data URL"))?;
            if !meta.contains(";base64") {
                return Err(bad_request("data URL must be base64-encoded"));
            }
            if content_type.is_empty() {
                content_type = meta
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
            }
            decode_base64(encoded)
        } else {
            decode_base64(data_field)
        }
        .map_err(|_| bad_request("invalid base64 data"))?;
        (filename, content_type, decoded)
    } else {
        let filename = query
            .filename
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                headers
                    .get("x-filename")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            });
        (filename, header_content_type.clone(), body.to_vec())
    };

    let Some(filename) = raw_filename
        .as_deref()
        .and_then(sanitize_attachment_filename)
    else {
        return Err(bad_request("filename is required"));
    };
    if data.is_empty() {
        return Err(bad_request("attachment data must not be empty"));
    }
    if data.len() > MAX_ATTACHMENT_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "error": format!(
                    "attachment exceeds the {MAX_ATTACHMENT_BYTES}-byte limit"
                )
            })),
        ));
    }
    let content_type = declared_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !ATTACHMENT_CONTENT_TYPES.contains(&content_type.as_str()) {
        return Err(bad_request(
            "unsupported attachment type: only PNG, JPEG, GIF and WebP images are allowed",
        ));
    }
    if sniff_image_content_type(&data) != Some(content_type.as_str()) {
        return Err(bad_request(
            "attachment content does not match its declared image type",
        ));
    }

    let now = Utc::now().to_rfc3339();
    let (uploaded_by, uploader_name, sent_to_agent, sent_at): (
        Option<String>,
        String,
        i64,
        Option<String>,
    ) = if let Some(scope) = &user.api_token {
        let card_agent_slug: Option<String> = card_row.get("agent_slug");
        let name = scope
            .agent_slug
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| card_agent_slug.filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| "agent".to_owned());
        (None, name, 1, Some(now.clone()))
    } else {
        (Some(user.id.clone()), user.name.clone(), 0, None)
    };

    let id = uuid::Uuid::new_v4().to_string();
    let size_bytes = data.len() as i64;
    sqlx::query(
        "INSERT INTO card_attachments \
         (id, card_id, filename, content_type, size_bytes, data, uploaded_by, \
          uploader_name, sent_to_agent, sent_at, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&card_id)
    .bind(&filename)
    .bind(&content_type)
    .bind(size_bytes)
    .bind(&data)
    .bind(&uploaded_by)
    .bind(&uploader_name)
    .bind(sent_to_agent)
    .bind(&sent_at)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;

    let attachment = CardAttachment {
        id,
        card_id: card_id.clone(),
        filename,
        content_type,
        size_bytes,
        uploaded_by,
        uploader_name,
        sent_to_agent: sent_to_agent != 0,
        sent_at,
        created_at: now,
    };
    let project_id: String = card_row.get("project_id");
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok((StatusCode::CREATED, Json(attachment.to_json())))
}

async fn list_card_attachments(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    attachment_card_row(&state, &user, &card_id).await?;
    let attachments = list_card_attachments_in_db(&state.pool, &card_id).await?;
    Ok(Json(Value::Array(
        attachments.iter().map(|a| a.to_json()).collect(),
    )))
}

/// Download one attachment's bytes. Authenticated like every other card
/// surface (Bearer tokens stay project-scoped), and served as a download
/// with a sandboxing CSP + nosniff so stored bytes can never execute in
/// the board origin.
async fn get_card_attachment(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath((card_id, attachment_id)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    attachment_card_row(&state, &user, &card_id).await?;
    let row = sqlx::query(
        &format!(
            "SELECT {ATTACHMENT_METADATA_COLUMNS}, data FROM card_attachments \
             WHERE id = ? AND card_id = ?"
        ),
    )
    .bind(&attachment_id)
    .bind(&card_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?
    .ok_or_else(not_found)?;
    let attachment = card_attachment_from_row(&row);
    let data: Vec<u8> = row.get("data");
    let content_type = HeaderValue::from_str(&attachment.content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let disposition = HeaderValue::from_str(&attachment_content_disposition(&attachment.filename))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"));
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, disposition),
            (
                header::HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'none'; sandbox"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache"),
            ),
        ],
        axum::body::Bytes::from(data),
    ))
}

/// Delete an attachment. Cookie users only: Bearer tokens are refused by
/// the route allowlist (403) and again here, mirroring "no delete for
/// tokens" for cards/comments.
async fn delete_card_attachment(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath((card_id, attachment_id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let card_row = attachment_card_row(&state, &user, &card_id).await?;
    if user.is_api_token() {
        return Err(forbidden());
    }
    let result = sqlx::query("DELETE FROM card_attachments WHERE id = ? AND card_id = ?")
        .bind(&attachment_id)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    if result.rows_affected() == 0 {
        return Err(not_found());
    }
    let project_id: String = card_row.get("project_id");
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(json!({ "status": "ok" })))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardTokenStatus {
    Valid,
    ExpiredOrRevoked,
    Missing,
}

/// Validity of a card's newest `board` CLI token. Mirroring the
/// coordinator token check, a token expiring within five minutes counts
/// as expired so the follow-up does not hand out a credential that dies
/// mid-turn.
async fn card_cli_token_status(state: &AppState, card_id: &str) -> CardTokenStatus {
    let row = sqlx::query(
        "SELECT expires_at, revoked_at FROM api_tokens \
         WHERE card_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(card_id)
    .fetch_optional(&state.pool)
    .await;
    match row {
        Ok(Some(row)) => {
            if row.get::<Option<String>, _>("revoked_at").is_some() {
                return CardTokenStatus::ExpiredOrRevoked;
            }
            let expires_at: String = row.get("expires_at");
            let threshold = (Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
            if expires_at <= threshold {
                CardTokenStatus::ExpiredOrRevoked
            } else {
                CardTokenStatus::Valid
            }
        }
        Ok(None) => CardTokenStatus::Missing,
        Err(err) => {
            tracing::warn!("failed to check card CLI token status: {err}");
            CardTokenStatus::Missing
        }
    }
}

/// Credential section for a follow-up prompt (send-to-agent and
/// request-changes), plus the attachment ids it mentions. When the card
/// already holds a valid token and nothing is attached, the session
/// keeps the credentials it was dispatched with: no token rotation, no
/// CLI help block, no board-context JSON. Otherwise (no valid token, or
/// pending attachments whose `board download` command needs the
/// plaintext token) a fresh token is minted and the full section is
/// delivered.
async fn follow_up_prompt_sections(
    state: &AppState,
    card_id: &str,
    project_id: &str,
    session_id: &str,
    agent_slug: Option<&str>,
) -> Result<(String, Vec<String>), (StatusCode, Json<Value>)> {
    let pending = unsent_attachments(&state.pool, card_id).await?;
    let pending_ids: Vec<String> = pending.iter().map(|a| a.id.clone()).collect();
    if pending.is_empty() && card_cli_token_status(state, card_id).await == CardTokenStatus::Valid {
        return Ok((String::new(), pending_ids));
    }
    let fresh_token = mint_api_token(
        &state.pool,
        project_id,
        Some(card_id),
        Some(session_id),
        agent_slug,
    )
    .await
    .map_err(internal_error)?;
    let attachments_section = attachments_prompt_section(state, &fresh_token, card_id, &pending);
    Ok((
        format!(
            "{attachments_section}{}",
            board_cli_section(state, &fresh_token, card_id, project_id)
        ),
        pending_ids,
    ))
}

async fn send_card_comment_to_agent(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath((card_id, comment_id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let card_row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(card_row) = card_row else {
        return Err(not_found());
    };
    let card_id: String = card_row.get("id");
    let Some(comment) = fetch_card_comment(&state.pool, &card_id, &comment_id).await? else {
        return Err(not_found());
    };
    if comment.sent_to_agent {
        return Err(bad_request("comment already sent to agent"));
    }
    let project_id: String = card_row.get("project_id");
    let list_id: String = card_row.get("list_id");
    let session_id: Option<String> = card_row.get("session_id");
    let Some(session_id) = session_id.filter(|s| !s.trim().is_empty()) else {
        return Err(bad_request("card has no session"));
    };
    let kind = card_list_kind(&state.pool, &list_id).await?;
    // Ready here implies ready-with-session (session checked above); its
    // list stays unchanged, unlike review which moves to in_progress below.
    if !matches!(
        kind.as_deref(),
        Some("in_progress") | Some("review") | Some("ready")
    ) {
        return Err(bad_request("card is not in progress or review"));
    }
    let agent_slug: Option<String> = card_row.get("agent_slug");
    let (credentials_section, unsent_attachment_ids) = follow_up_prompt_sections(
        &state,
        &card_id,
        &project_id,
        &session_id,
        agent_slug.as_deref(),
    )
    .await?;
    let prompt_text = format!(
        "Card comment from {}:\n{}\n\nPlease take this into account.{}",
        comment.author_name, comment.body, credentials_section
    );
    state
        .oc_post(
            &format!("/api/session/{session_id}/prompt"),
            &json!({ "text": prompt_text }),
        )
        .await
        .map_err(bad_gateway)?;
    mark_comments_sent(&state.pool, std::slice::from_ref(&comment_id)).await?;
    mark_attachments_sent(&state.pool, &unsent_attachment_ids).await?;
    if kind.as_deref() == Some("review") {
        let in_progress_id = list_id_for_kind(&state.pool, &project_id, "in_progress")
            .await?
            .ok_or_else(|| internal_error("in_progress list missing"))?;
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE cards SET list_id = ?, session_seen_active = 0, \
             review_status = NULL, review_verdict = NULL, review_feedback = NULL, \
             review_error = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(&in_progress_id)
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    }
    let row = fetch_comment_row(&state.pool, &comment_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(comment_json(&row)))
}

/// Deliver feedback to the card's existing session using the same
/// follow-up path as human Request changes: reuse the card's board CLI
/// token when valid (re-mint only when needed), send pending attachments,
/// prompt the session, and mark included comments/attachments sent.
async fn deliver_card_feedback(
    state: &AppState,
    card_id: &str,
    project_id: &str,
    row: &sqlx::sqlite::SqliteRow,
    feedback: &str,
    include_comments: bool,
) -> Result<(), (StatusCode, Json<Value>)> {
    let session_id: Option<String> = row.get("session_id");
    let Some(session_id) = session_id.filter(|s| !s.is_empty()) else {
        return Err(bad_request("card has no session"));
    };
    let unsent = if include_comments {
        unsent_comments(&state.pool, card_id).await?
    } else {
        Vec::new()
    };
    let unsent_ids: Vec<String> = unsent.iter().map(|c| c.id.clone()).collect();
    let prompt_text = if unsent.is_empty() {
        feedback.to_owned()
    } else {
        format!("{}{}", feedback, comments_prompt_section(&unsent))
    };
    // Follow-up: keep the card's existing `board` CLI token when it is
    // still valid, so a comment/feedback prompt does not repeat the CLI
    // help block or rotate credentials mid-session.
    let agent_slug: Option<String> = row.get("agent_slug");
    let (credentials_section, unsent_attachment_ids) = follow_up_prompt_sections(
        state,
        card_id,
        project_id,
        &session_id,
        agent_slug.as_deref(),
    )
    .await?;
    // Images attached since the last prompt travel with the feedback.
    let prompt_text = format!("{prompt_text}{credentials_section}");
    state
        .oc_post(
            &format!("/api/session/{session_id}/prompt"),
            &json!({ "text": prompt_text }),
        )
        .await
        .map_err(bad_gateway)?;
    mark_comments_sent(&state.pool, &unsent_ids).await?;
    mark_attachments_sent(&state.pool, &unsent_attachment_ids).await?;
    Ok(())
}

async fn request_changes_card(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let project_id: String = row.get("project_id");
    let list_id: String = row.get("list_id");
    if card_list_kind(&state.pool, &list_id).await?.as_deref() != Some("review") {
        return Err(bad_request("card is not in review"));
    }
    let feedback = payload
        .get("feedback")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if feedback.is_empty() {
        return Err(bad_request("feedback is required"));
    }
    let include_comments = payload
        .get("include_comments")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    deliver_card_feedback(
        &state,
        &card_id,
        &project_id,
        &row,
        &feedback,
        include_comments,
    )
    .await?;
    let in_progress_id = list_id_for_kind(&state.pool, &project_id, "in_progress")
        .await?
        .ok_or_else(|| internal_error("in_progress list missing"))?;
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET list_id = ?, session_seen_active = 0, \
         review_status = NULL, review_verdict = NULL, review_feedback = NULL, \
         review_error = NULL, updated_at = ? WHERE id = ?",
    )
    .bind(&in_progress_id)
    .bind(&now)
    .bind(&card_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    let updated = updated_card_json(&state, &card_id).await?;
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(updated))
}

/// Abandon a card's current session the way `retry_card` does: cancel any
/// pending form best-effort, interrupt the session tree best-effort (an
/// upstream failure must not block recovery), revoke the card's tokens,
/// clear every dispatch field so the next tick redispatches, and post an
/// outcome comment naming the reason. The caller owns the list/pin/model
/// UPDATE; this only clears session state.
async fn abandon_card_session(
    state: &AppState,
    card_id: &str,
    old_session_id: &str,
    reason: &str,
) {
    cancel_pending_forms_best_effort(state, old_session_id).await;
    if let Err(err) = interrupt_session_tree(state, old_session_id).await {
        tracing::warn!("upstream interrupt failed for abandoned session {old_session_id}: {err}");
    }
    revoke_api_tokens_for_card_best_effort(&state.pool, card_id).await;
    let now = Utc::now().to_rfc3339();
    let _ = sqlx::query(
        "UPDATE cards SET session_id = NULL, dispatched_at = NULL, \
         session_seen_active = 0, last_error = NULL, dispatch_warning = NULL, \
         permission_pending = 0, permission_request_id = NULL, \
         live_child_sessions = '[]', updated_at = ? WHERE id = ?",
    )
    .bind(&now)
    .bind(card_id)
    .execute(&state.pool)
    .await;
    post_outcome_comment(
        &state.pool,
        card_id,
        &format!(
            "Abandoned session {old_session_id} ({reason}); the card will be redispatched on the next coordinator tick."
        ),
    )
    .await;
}

/// Whether a card row is in Ready-pending-acceptance (session assigned,
/// never seen active) or Blocked — the states where changing the pin/model
/// or moving back to Ready must abandon the old session.
fn card_is_pending_or_blocked(kind: Option<&str>, session_id: Option<&str>, seen_active: i64) -> bool {
    match kind {
        Some("blocked") => true,
        Some("ready") => {
            session_id.map(|s| !s.trim().is_empty()).unwrap_or(false) && seen_active == 0
        }
        _ => false,
    }
}

async fn retry_card(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let project_id: String = row.get("project_id");
    let list_id: String = row.get("list_id");
    let kind = card_list_kind(&state.pool, &list_id).await?;
    let old_session_id_pre: Option<String> = row
        .get::<Option<String>, _>("session_id")
        .filter(|s| !s.trim().is_empty());
    let seen_active_pre: i64 = row
        .try_get::<Option<i64>, _>("session_seen_active")
        .ok()
        .flatten()
        .unwrap_or(0);
    // Blocked cards retry as before; a Ready card stuck in pending
    // acceptance (session assigned, never seen active) can also be
    // restarted from the drawer — it abandons the dead session and the
    // next tick redispatches. A plain Ready card (no session) still 400s.
    if !card_is_pending_or_blocked(kind.as_deref(), old_session_id_pre.as_deref(), seen_active_pre) {
        return Err(bad_request("card is not blocked"));
    }
    // Retrying abandons the old session. When it was paused on an agent
    // question, cancel the pending form upstream and kill its token so
    // the orphaned session cannot linger (or act) after the retry.
    let old_session_id: Option<String> = row.get("session_id");
    if let Some(old_session_id) =
        old_session_id.filter(|s| !s.trim().is_empty())
    {
        cancel_pending_forms_best_effort(&state, &old_session_id).await;
        if let Err(err) = interrupt_session_tree(&state, &old_session_id).await {
            tracing::warn!("upstream interrupt failed for session {old_session_id}: {err}");
        }
        revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
    }
    let ready_id = list_id_for_kind(&state.pool, &project_id, "ready")
        .await?
        .ok_or_else(|| internal_error("ready list missing"))?;
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET list_id = ?, last_error = NULL, session_seen_active = 0, \
         session_id = NULL, dispatched_at = NULL, dispatch_warning = NULL, \
         permission_pending = 0, permission_request_id = NULL, \
         updated_at = ? WHERE id = ?",
    )
    .bind(&ready_id)
    .bind(&now)
    .bind(&card_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    let updated = updated_card_json(&state, &card_id).await?;
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(updated))
}

async fn interrupt_card(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = fetch_card_row(&state.pool, &card_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let card_id: String = row.get("id");
    let project_id: String = row.get("project_id");
    let list_id: String = row.get("list_id");
    let kind = card_list_kind(&state.pool, &list_id).await?;
    let session_id: Option<String> = row.get("session_id");
    let session_id = session_id.filter(|s| !s.is_empty());
    // Allowed from in_progress, or from Ready while pending acceptance
    // (Ready with a session). Ready without a session is rejected below
    // as "card is not in progress" for the eligible-kind check.
    let eligible = matches!(kind.as_deref(), Some("in_progress"))
        || (kind.as_deref() == Some("ready") && session_id.is_some());
    if !eligible {
        return Err(bad_request("card is not in progress"));
    }
    let Some(session_id) = session_id else {
        return Err(bad_request("card has no session"));
    };
    // Best effort: an upstream failure must not 502 the interrupt or leave
    // the card attached to the dead session. Log it and clear local state.
    // The whole session tree is interrupted (descendants first) so no
    // background subagent keeps writing into the abandoned worktree.
    if let Err(err) = interrupt_session_tree(&state, &session_id).await {
        tracing::warn!("upstream interrupt failed for session {session_id}: {err}");
    }
    let ready_id = list_id_for_kind(&state.pool, &project_id, "ready")
        .await?
        .ok_or_else(|| internal_error("ready list missing"))?;
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET list_id = ?, session_id = NULL, agent_id = NULL, \
         agent_slug = NULL, session_seen_active = 0, dispatched_at = NULL, \
         dispatch_warning = NULL, permission_pending = 0, \
         permission_request_id = NULL, live_child_sessions = '[]', \
         updated_at = ? WHERE id = ?",
    )
    .bind(&ready_id)
    .bind(&now)
    .bind(&card_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    // The session is stopped: its `board` CLI token dies with it.
    revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
    post_outcome_comment(
        &state.pool,
        &card_id,
        &format!("Interrupted by {}.", user.name),
    )
    .await;
    let updated = updated_card_json(&state, &card_id).await?;
    publish_board_changed(&state, &project_id, Some(&card_id));
    Ok(Json(updated))
}

// ---------------------------------------------------------------------------
// Coordinator chat
// ---------------------------------------------------------------------------

fn text_from_content_part(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(text_from_content_part)
            .collect::<Vec<_>>()
            .join(""),
        Value::Object(_) => {
            if let Some(kind) = value.get("type").and_then(Value::as_str) {
                if kind != "text" {
                    // Still accept {text} parts without a usable type check
                    // only when type is "text"; other typed parts are skipped
                    // unless they carry no text of their own below.
                    if value.get("text").and_then(Value::as_str).is_none() {
                        return String::new();
                    }
                    if kind != "text" {
                        return String::new();
                    }
                }
            }
            if let Some(text) = value.get("text").and_then(Value::as_str) {
                return text.to_owned();
            }
            if let Some(content) = value.get("content") {
                return text_from_content_part(content);
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn assistant_text_from_item(item: &Value) -> Option<String> {
    for key in ["content", "parts", "text"] {
        if let Some(value) = item.get(key) {
            let text = text_from_content_part(value);
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn count_assistant_messages(value: &Value) -> usize {
    let items: &[Value] = if let Some(array) = value.as_array() {
        array
    } else if let Some(array) = value.get("data").and_then(Value::as_array) {
        array
    } else {
        return 0;
    };
    let mut count = 0;
    for item in items {
        if let Some(role) = item.get("role").and_then(Value::as_str) {
            if role == "assistant" {
                count += 1;
            }
        } else if item.get("type").and_then(Value::as_str) == Some("assistant") {
            count += 1;
        }
    }
    count
}

fn message_items(value: &Value) -> Vec<&Value> {
    if let Some(items) = value.as_array() {
        return items.iter().collect();
    }
    if let Some(items) = value.get("data").and_then(Value::as_array) {
        return items.iter().collect();
    }
    Vec::new()
}

fn is_assistant_item(item: &Value) -> bool {
    if let Some(role) = item.get("role").and_then(Value::as_str) {
        return role == "assistant";
    }
    if let Some(kind) = item.get("type").and_then(Value::as_str) {
        return kind == "assistant";
    }
    false
}

/// Assistant items in the same oldest-first order
/// `extract_assistant_texts` uses (stable sort by `time.created` when
/// any timestamps are present).
fn sorted_assistant_items(value: &Value) -> Vec<&Value> {
    let created = |item: &Value| {
        item.get("time")
            .and_then(|time| time.get("created"))
            .and_then(Value::as_f64)
    };
    let mut items: Vec<&Value> = message_items(value)
        .into_iter()
        .filter(|item| is_assistant_item(item))
        .collect();
    if items.iter().any(|item| created(item).is_some()) {
        items.sort_by(|a, b| match (created(a), created(b)) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
    }
    items
}

fn count_idle_items(value: &Value) -> usize {
    message_items(value)
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("idle"))
        .count()
}

fn assistant_item_parts(item: &Value) -> Vec<&Value> {
    for key in ["content", "parts"] {
        if let Some(parts) = item.get(key).and_then(Value::as_array) {
            return parts.iter().collect();
        }
    }
    Vec::new()
}

/// Snapshot of everything that counts as progress toward the reply:
/// item ids/types, finish markers, completion timestamps and every
/// content part's type, text (including reasoning), tool name and
/// tool state. A tool executing inside an existing item (live bug:
/// status text + running `shell` part in one item, counts unchanged
/// for seconds) therefore still changes/resets the snapshot's
/// stability window via the in-flight check below, and reasoning
/// streaming resets it here.
fn chat_messages_snapshot(value: &Value, joined_texts: &str) -> String {
    let mut snapshot = joined_texts.to_owned();
    for item in message_items(value) {
        snapshot.push('|');
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            snapshot.push_str(id);
        }
        snapshot.push(':');
        for key in ["type", "role", "finish"] {
            if let Some(text) = item.get(key).and_then(Value::as_str) {
                snapshot.push_str(text);
                snapshot.push('/');
            }
        }
        let completed = item
            .get("time")
            .and_then(|time| time.get("completed"))
            .is_some();
        snapshot.push_str(if completed { "C" } else { "-" });
        for part in assistant_item_parts(item) {
            snapshot.push('[');
            if let Some(kind) = part.get("type").and_then(Value::as_str) {
                snapshot.push_str(kind);
            }
            snapshot.push(':');
            snapshot.push_str(&text_from_content_part(part));
            if let Some(name) = part.get("name").and_then(Value::as_str) {
                snapshot.push('#');
                snapshot.push_str(name);
            }
            if let Some(status) = part
                .get("state")
                .and_then(|state| state.get("status"))
                .and_then(Value::as_str)
            {
                snapshot.push('#');
                snapshot.push_str(status);
            }
            snapshot.push(']');
        }
    }
    snapshot
}

/// Whether an assistant step is still in flight (more of the same
/// turn is coming): `finish:"tool-calls"`, a tool part that has not
/// completed, or a real-shaped step (tool/reasoning parts or a finish
/// marker) with no `time.completed` yet. Legacy text-only items carry
/// none of these signals and are never in flight.
fn assistant_step_in_flight(item: &Value) -> bool {
    match item.get("finish").and_then(Value::as_str) {
        Some("tool-calls") => return true,
        Some("stop") => return false,
        _ => {}
    }
    let parts = assistant_item_parts(item);
    let mut has_tool = false;
    let mut has_reasoning = false;
    for part in &parts {
        match part.get("type").and_then(Value::as_str) {
            Some("tool") => {
                has_tool = true;
                match part
                    .get("state")
                    .and_then(|state| state.get("status"))
                    .and_then(Value::as_str)
                {
                    Some("completed") | Some("error") | Some("failed") => {}
                    _ => return true,
                }
            }
            Some("reasoning") => has_reasoning = true,
            _ => {}
        }
    }
    let completed = item
        .get("time")
        .and_then(|time| time.get("completed"))
        .is_some();
    !completed && (has_tool || has_reasoning || item.get("finish").is_some())
}

/// Whether an assistant step carries any real-v2 progress signals
/// (finish marker, completion timestamp, tool/reasoning parts).
/// Legacy text-only steps have none; their completion may safely use
/// the short stability window even if an active set still lists the
/// session.
fn assistant_step_has_progress_signals(item: &Value) -> bool {
    if item.get("finish").is_some() {
        return true;
    }
    if item
        .get("time")
        .and_then(|time| time.get("completed"))
        .is_some()
    {
        return true;
    }
    assistant_item_parts(item)
        .iter()
        .any(|part| matches!(part.get("type").and_then(Value::as_str), Some("tool" | "reasoning")))
}

fn item_created(item: &Value) -> Option<f64> {
    item.get("time")
        .and_then(|time| time.get("created"))
        .and_then(Value::as_f64)
}

/// Messages in oldest-first order when the upstream carries
/// `time.created`. Real OpenCode lists newest-first; legacy fakes
/// without timestamps keep their original order. The sort is stable,
/// so equal timestamps keep their original relative order.
fn sorted_message_items(value: &Value) -> Vec<&Value> {
    let mut ordered = message_items(value);
    if ordered.iter().any(|item| item_created(item).is_some()) {
        ordered.sort_by(|a, b| match (item_created(a), item_created(b)) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
    }
    ordered
}

/// Whether an item is an assistant step (role/type when present;
/// untyped legacy items are treated as assistant, matching the
/// pre-existing extractor semantics).
fn item_is_assistant(item: &Value) -> bool {
    if let Some(role) = item.get("role").and_then(Value::as_str) {
        role == "assistant"
    } else if let Some(kind) = item.get("type").and_then(Value::as_str) {
        kind == "assistant"
    } else {
        true
    }
}

/// Assistant text entries (item + text) in oldest-first order.
fn assistant_text_entries(value: &Value) -> Vec<(&Value, String)> {
    let mut entries = Vec::new();
    for item in sorted_message_items(value) {
        if !item_is_assistant(item) {
            continue;
        }
        if let Some(text) = assistant_text_from_item(item) {
            if !text.trim().is_empty() {
                entries.push((item, text));
            }
        }
    }
    entries
}

fn extract_assistant_texts(value: &Value) -> Vec<String> {
    assistant_text_entries(value)
        .into_iter()
        .map(|(_, text)| text)
        .collect()
}

/// Snapshot of the reply baseline taken before prompting. The upstream
/// `/message` endpoint is windowed (newest 50 items, cursor-paginated),
/// so a plain assistant-text COUNT is not stable: the window slides as
/// a multi-step turn streams, dropping old texts and invalidating the
/// count. When message ids/timestamps are available, anchor the
/// baseline to them instead; legacy timestamp-less fakes fall back to
/// the old count-based slice.
#[derive(Default)]
struct ReplyBaseline {
    ids: HashSet<String>,
    newest_created: Option<f64>,
    assistant_texts: usize,
    idle_items: usize,
}

impl ReplyBaseline {
    fn from_value(value: &Value) -> Self {
        let mut ids = HashSet::new();
        let mut newest_created: Option<f64> = None;
        for item in message_items(value) {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                ids.insert(id.to_owned());
            }
            if let Some(created) = item_created(item) {
                newest_created = Some(newest_created.map_or(created, |newest| newest.max(created)));
            }
        }
        Self {
            ids,
            newest_created,
            assistant_texts: extract_assistant_texts(value).len(),
            idle_items: count_idle_items(value),
        }
    }

    fn anchored(&self) -> bool {
        !self.ids.is_empty() || self.newest_created.is_some()
    }

    /// Serialized onto the durable turn row so a later reconcile pass
    /// (a different process, after a restart) still knows which upstream
    /// items predate the turn.
    fn to_json(&self) -> Value {
        json!({
            "ids": self.ids.iter().cloned().collect::<Vec<_>>(),
            "newest_created": self.newest_created,
            "assistant_texts": self.assistant_texts,
            "idle_items": self.idle_items,
        })
    }

    fn from_json(value: &Value) -> Self {
        let ids = value
            .get("ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            ids,
            newest_created: value.get("newest_created").and_then(Value::as_f64),
            assistant_texts: value
                .get("assistant_texts")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            idle_items: value
                .get("idle_items")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
        }
    }
}

fn item_is_new(item: &Value, baseline: &ReplyBaseline) -> bool {
    if let Some(id) = item.get("id").and_then(Value::as_str) {
        return !baseline.ids.contains(id);
    }
    match item_created(item) {
        Some(created) => baseline.newest_created.is_none_or(|newest| created > newest),
        None => false,
    }
}

/// Assistant texts belonging to the current turn, independent of the
/// upstream window sliding underneath them.
fn assistant_texts_since(value: &Value, baseline: &ReplyBaseline) -> Vec<String> {
    let entries = assistant_text_entries(value);
    if baseline.anchored() {
        entries
            .into_iter()
            .filter(|(item, _)| item_is_new(item, baseline))
            .map(|(_, text)| text)
            .collect()
    } else {
        entries
            .into_iter()
            .skip(baseline.assistant_texts)
            .map(|(_, text)| text)
            .collect()
    }
}

/// Full assistant items belonging to the current turn (cloned
/// verbatim), in the same oldest-first order and baseline semantics
/// as `assistant_texts_since` — but NOT filtered to text-bearing
/// items, so tool-only steps are included. Anchored baselines use
/// item identity/timestamps; legacy timestamp-less upstreams fall
/// back to position relative to the baseline text count.
fn assistant_items_since(value: &Value, baseline: &ReplyBaseline) -> Vec<Value> {
    let mut items = Vec::new();
    if baseline.anchored() {
        for item in sorted_message_items(value) {
            if item_is_assistant(item) && item_is_new(item, baseline) {
                items.push(item.clone());
            }
        }
    } else {
        let mut texts_seen = 0usize;
        for item in sorted_message_items(value) {
            if !item_is_assistant(item) {
                continue;
            }
            if texts_seen >= baseline.assistant_texts {
                items.push(item.clone());
            }
            if assistant_text_from_item(item).is_some_and(|t| !t.trim().is_empty()) {
                texts_seen += 1;
            }
        }
    }
    items
}

/// Every upstream part of the current turn, flattened in order
/// across its assistant items: text, reasoning, tool (with state:
/// status/input/output/error/diffs) and step parts are preserved
/// verbatim. Items carrying only a top-level text (legacy shapes
/// with no `content`/`parts` array) synthesize a single text part so
/// persisted history is never emptier than the captured reply text.
fn assistant_parts_since(value: &Value, baseline: &ReplyBaseline) -> Vec<Value> {
    flattened_assistant_parts(assistant_items_since(value, baseline).iter())
}

/// Every upstream part of the given assistant items, in order: item parts are
/// preserved verbatim, and items carrying only a top-level text (legacy
/// shapes with no `content`/`parts` array) synthesize a single text part so
/// persisted history is never emptier than the captured reply text.
fn flattened_assistant_parts<'a>(items: impl IntoIterator<Item = &'a Value>) -> Vec<Value> {
    let mut parts = Vec::new();
    for item in items {
        let item_parts = assistant_item_parts(item);
        if item_parts.is_empty() {
            if let Some(text) = assistant_text_from_item(item) {
                if !text.trim().is_empty() {
                    parts.push(json!({ "type": "text", "text": text }));
                }
            }
        } else {
            for part in item_parts {
                parts.push(part.clone());
            }
        }
    }
    parts
}

fn has_new_idle_item(value: &Value, baseline: &ReplyBaseline) -> bool {
    if baseline.anchored() {
        message_items(value).into_iter().any(|item| {
            item.get("type").and_then(Value::as_str) == Some("idle")
                && item_is_new(item, baseline)
        })
    } else {
        count_idle_items(value) > baseline.idle_items
    }
}

/// Whether the newest assistant step has reached a terminal marker — a new
/// idle item or a `finish: "stop"` — and is no longer in flight. A marker
/// never ends a turn while the newest step is still streaming (an idle item
/// can appear between steps, and finishing early drops a later step
/// carrying board-actions). Shared by the blocking capture loop, its
/// final-snapshot fetch and the durable-turn reconciler so all three
/// recognise a completed upstream turn identically.
fn assistant_turn_terminal(
    newest_step: Option<&Value>,
    value: &Value,
    baseline: &ReplyBaseline,
) -> bool {
    !newest_step.is_some_and(assistant_step_in_flight)
        && (has_new_idle_item(value, baseline)
            || newest_step
                .and_then(|item| item.get("finish"))
                .and_then(Value::as_str)
                == Some("stop"))
}

fn find_fenced_block(text: &str, label: &str) -> Option<(usize, usize, String)> {
    let needle = format!("```{label}");
    let start = text.find(&needle)?;
    let after = start + needle.len();
    let inner_start = text[after..]
        .find('\n')
        .map(|idx| after + idx + 1)
        .unwrap_or(after);
    // A string value inside the JSON may itself contain a ``` sequence
    // (e.g. a card description quoting a fenced block — the 2026-12-13
    // recurrence): the first ``` is NOT necessarily the closing fence.
    // Try each candidate closing fence in order and take the first one
    // whose inner text parses as a complete actions block; a nested
    // fence truncates mid-string (EOF error, no clean parse), the real
    // closing fence parses cleanly. When no candidate parses cleanly,
    // keep the candidate that salvages the most complete actions
    // (earliest on ties, preserving the previous first-fence behaviour
    // for genuinely malformed blocks).
    let mut best: Option<(usize, String, usize)> = None;
    let mut search_from = inner_start;
    while let Some(close_rel) = text.get(search_from..).and_then(|rest| rest.find("```")) {
        let close = search_from + close_rel;
        let inner = text[inner_start..close].to_owned();
        let parsed = parse_actions_block(&inner);
        if parsed.error.is_none() {
            return Some((start, close + 3, inner));
        }
        let salvaged = parsed.actions.len();
        if best.as_ref().is_none_or(|(_, _, count)| salvaged > *count) {
            best = Some((close + 3, inner, salvaged));
        }
        search_from = close + 3;
    }
    if let Some((end, inner, _)) = best {
        return Some((start, end, inner));
    }
    Some((
        start,
        text.len(),
        text[inner_start.min(text.len())..].to_owned(),
    ))
}

/// Actions parsed from a coordinator reply, plus an optional parse
/// error. When `error` is set alongside actions, the actions are the
/// complete prefix salvaged from a malformed block (truncated
/// mid-action) and the caller reports the loss as a `parse_block`
/// entry after applying them; with no actions it is the strict-parse
/// failure exactly as before.
struct ParsedReplyActions {
    actions: Vec<Value>,
    error: Option<String>,
}

/// Normalize the common single-key nested action shape some models emit
/// (`{"create_card": {"title": ...}}`) into the documented flat shape
/// (`{"op": "create_card", "title": ...}`) at parse time. Flat actions
/// (with a non-empty `"op"`) are left untouched, as are multi-key /
/// non-object actions (which then surface as actionable errors).
fn normalize_action(action: Value) -> Value {
    if action
        .get("op")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
    {
        return action;
    }
    let Value::Object(map) = &action else {
        return action;
    };
    if map.len() != 1 {
        return action;
    }
    let Some((key, inner)) = map.iter().next() else {
        return action;
    };
    let Some(inner_obj) = inner.as_object() else {
        return action;
    };
    let key = key.trim();
    if key.is_empty() {
        return action;
    }
    let mut flat = inner_obj.clone();
    // The outer operation key is authoritative even if the inner object
    // carried a conflicting `"op"`.
    flat.insert("op".to_owned(), Value::String(key.to_owned()));
    Value::Object(flat)
}

fn normalize_actions(actions: Vec<Value>) -> Vec<Value> {
    actions.into_iter().map(normalize_action).collect()
}

fn actions_from_value(value: &Value) -> Option<Vec<Value>> {
    if let Some(actions) = value.get("actions").and_then(Value::as_array) {
        return Some(normalize_actions(actions.clone()));
    }
    value.as_array().map(|actions| normalize_actions(actions.clone()))
}

/// Close any containers left open at EOF (the live OPENCO-18 failure:
/// a 12.5k block missing only its final `}`). Returns `None` when the
/// text ends inside a string — closing that would invent data, so the
/// caller salvages the complete actions instead. A trailing comma is
/// dropped first.
fn repair_json_suffix(text: &str) -> Option<String> {
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' => stack.push(ch),
            '}' | ']' => {
                stack.pop();
            }
            _ => {}
        }
    }
    if in_string || escaped {
        return None;
    }
    let mut repaired = text.to_owned();
    while matches!(repaired.trim_end().chars().last(), Some(',')) {
        let cut = repaired.trim_end().len() - 1;
        repaired.truncate(cut);
    }
    for open in stack.iter().rev() {
        repaired.push(if *open == '{' { '}' } else { ']' });
    }
    Some(repaired)
}

/// Stream-parse the complete action objects from a malformed actions
/// array (`{"actions":[ … ]}` or a bare `[ … ]`), stopping at the
/// first incomplete/garbled element. Returns the salvaged actions and
/// the offset in `text` just past the last one.
fn salvage_actions(text: &str) -> (Vec<Value>, Option<usize>) {
    let array_start = if let Some(key_at) = text.find("\"actions\"") {
        match text[key_at..].find('[') {
            Some(rel) => key_at + rel,
            None => return (Vec::new(), None),
        }
    } else if let Some(at) = text.find('[') {
        at
    } else {
        return (Vec::new(), None);
    };
    let bytes = text.as_bytes();
    let mut idx = array_start + 1;
    let mut actions = Vec::new();
    let mut consumed = None;
    loop {
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\n' | b'\r' | b'\t' | b',') {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] == b']' {
            break;
        }
        let mut stream =
            serde_json::Deserializer::from_str(&text[idx..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                let normalized = normalize_action(value);
                if normalized
                    .get("op")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
                {
                    idx += stream.byte_offset();
                    consumed = Some(idx);
                    actions.push(normalized);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (actions, consumed)
}

/// Strict parse first; on failure, suffix-repair (missing closers),
/// then salvage of the complete action objects. See
/// `ParsedReplyActions`.
fn parse_actions_block(inner: &str) -> ParsedReplyActions {
    let trimmed = inner.trim();
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => match actions_from_value(&value) {
            Some(actions) => ParsedReplyActions {
                actions,
                error: None,
            },
            None => ParsedReplyActions {
                actions: Vec::new(),
                error: Some(
                    "missing actions array in board-actions block — re-emit the block as \
                     {\"actions\":[...]}"
                        .to_owned(),
                ),
            },
        },
        Err(err) => {
            if let Some(repaired) = repair_json_suffix(trimmed) {
                if let Ok(value) = serde_json::from_str::<Value>(&repaired) {
                    if let Some(actions) = actions_from_value(&value) {
                        return ParsedReplyActions {
                            actions,
                            error: None,
                        };
                    }
                }
            }
            let (salvaged, _) = salvage_actions(trimmed);
            if salvaged.is_empty() {
                ParsedReplyActions {
                    actions: Vec::new(),
                    // Actionable, not just the serde error: the turn must
                    // not end as if the (dropped) actions succeeded, and
                    // the next coordinator turn is told to re-emit.
                    error: Some(format!(
                        "board-actions block failed to parse and no actions were applied from it \
                         — re-emit the block as valid JSON (avoid literal triple backticks \
                         inside string values): {err}"
                    )),
                }
            } else {
                let recovered = salvaged.len();
                ParsedReplyActions {
                    actions: salvaged,
                    error: Some(format!(
                        "recovered {recovered} complete action(s) from malformed board-actions block: {err}; \
                         re-emit the remaining actions in a corrected board-actions block \
                         (avoid literal triple backticks inside string values)"
                    )),
                }
            }
        }
    }
}

fn parse_reply_actions(reply_raw: &str) -> (String, ParsedReplyActions) {
    let block = find_fenced_block(reply_raw, "board-actions").or_else(|| {
        find_fenced_block(reply_raw, "json").filter(|(_, _, inner)| inner.contains("actions"))
    });
    let Some((start, end, inner)) = block else {
        return parse_bare_reply_actions(reply_raw);
    };
    let mut reply_text = format!("{}{}", &reply_raw[..start], &reply_raw[end..])
        .trim()
        .to_owned();
    if reply_text.is_empty() {
        reply_text = reply_raw
            .lines()
            .filter(|line| !line.trim_start().starts_with("```"))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_owned();
    }
    (reply_text, parse_actions_block(&inner))
}

/// Whether the failed JSON fragment starting at `start` looks like an
/// intended actions block: the `actions` key belongs to this opening
/// brace (no intervening `{`/`[` opens a different fragment). This
/// keeps plain prose such as `{maybe} … actions` from erroring while
/// still flagging a malformed `{"actions": …}` block.
fn bare_actions_fragment(text: &str, start: usize) -> bool {
    let after_open = text[start + 1..].trim_start();
    if after_open.starts_with("\"actions\"") || after_open.starts_with("actions") {
        return true;
    }
    if let Some(rel) = text[start..].find("\"actions\"") {
        let actions_at = start + rel;
        return !text[start + 1..actions_at].contains(['{', '[']);
    }
    false
}

/// Scan a reply with no fenced block for a bare JSON actions value
/// (`{"actions":[…]}` or a bare array of action objects) anywhere in
/// the text. The first complete JSON value that carries actions wins;
/// its span is stripped from the reply. A malformed actions-looking
/// fragment yields the same `Err` the fenced path produces (surfaced
/// to the caller as a `parse_block` entry); anything else is a plain
/// reply with no actions.
fn parse_bare_reply_actions(reply_raw: &str) -> (String, ParsedReplyActions) {
    let trimmed = reply_raw.trim().to_owned();
    for (start, ch) in reply_raw.char_indices() {
        if ch != '{' && ch != '[' {
            continue;
        }
        let fragment = &reply_raw[start..];
        let mut stream =
            serde_json::Deserializer::from_str(fragment).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                let actions = if let Some(actions) =
                    value.get("actions").and_then(Value::as_array)
                {
                    Some(normalize_actions(actions.clone()))
                } else if value.as_array().is_some_and(|items| {
                    !items.is_empty()
                        && items.iter().all(|item| {
                            normalize_action(item.clone())
                                .get("op")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .is_some_and(|s| !s.is_empty())
                        })
                }) {
                    value.as_array().map(|items| normalize_actions(items.clone()))
                } else {
                    None
                };
                if let Some(actions) = actions {
                    let end = start + stream.byte_offset();
                    let reply_text = format!("{}{}", &reply_raw[..start], &reply_raw[end..])
                        .trim()
                        .to_owned();
                    return (
                        reply_text,
                        ParsedReplyActions {
                            actions,
                            error: None,
                        },
                    );
                }
            }
            Some(Err(err)) => {
                if bare_actions_fragment(reply_raw, start) {
                    // Same recovery as the fenced path: suffix-repair
                    // (missing closers), else salvage complete actions.
                    let parsed = parse_actions_block(fragment);
                    if !parsed.actions.is_empty() || parsed.error.is_some() {
                        let (_, consumed) = salvage_actions(fragment);
                        let mut end = consumed
                            .map(|used| start + used)
                            .unwrap_or(reply_raw.len());
                        // Also strip a directly following `]`/`}` the
                        // salvage stopped short of.
                        while end < reply_raw.len()
                            && matches!(reply_raw.as_bytes()[end], b']' | b'}')
                        {
                            end += 1;
                        }
                        let reply_text =
                            format!("{}{}", &reply_raw[..start], &reply_raw[end..])
                                .trim()
                                .to_owned();
                        return (reply_text, parsed);
                    }
                    return (
                        trimmed,
                        ParsedReplyActions {
                            actions: Vec::new(),
                            error: Some(err.to_string()),
                        },
                    );
                }
            }
            None => {
                if bare_actions_fragment(reply_raw, start) {
                    return (
                        trimmed,
                        ParsedReplyActions {
                            actions: Vec::new(),
                            error: Some("incomplete JSON actions block".to_owned()),
                        },
                    );
                }
            }
        }
    }
    (
        trimmed,
        ParsedReplyActions {
            actions: Vec::new(),
            error: None,
        },
    )
}

async fn resolve_chat_list(
    pool: &SqlitePool,
    project_id: &str,
    ident: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, name, kind FROM lists WHERE project_id = ? \
         ORDER BY position ASC, created_at ASC, rowid ASC",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    let trimmed = ident.trim();
    if trimmed.is_empty() {
        for row in &rows {
            let kind: String = row.get("kind");
            if kind == "backlog" {
                return Ok(Some((row.get("id"), kind)));
            }
        }
        return Ok(None);
    }
    for row in &rows {
        let id: String = row.get("id");
        if id == trimmed {
            return Ok(Some((id, row.get("kind"))));
        }
    }
    for row in &rows {
        let kind: String = row.get("kind");
        if kind == trimmed {
            return Ok(Some((row.get("id"), kind)));
        }
    }
    for row in &rows {
        let kind: String = row.get("kind");
        if kind.eq_ignore_ascii_case(trimmed) {
            return Ok(Some((row.get("id"), kind)));
        }
    }
    for row in &rows {
        let name: String = row.get("name");
        if name.eq_ignore_ascii_case(trimmed) {
            return Ok(Some((row.get("id"), row.get("kind"))));
        }
    }
    Ok(None)
}

async fn chat_max_position(pool: &SqlitePool, list_id: &str) -> Result<f64, String> {
    let max_position: Option<f64> =
        sqlx::query_scalar("SELECT MAX(position) FROM cards WHERE list_id = ?")
            .bind(list_id)
            .fetch_one(pool)
            .await
            .map_err(|err| err.to_string())?;
    Ok(max_position.map(|max| max + 1.0).unwrap_or(0.0))
}

async fn fetch_card_in_project(
    pool: &SqlitePool,
    project_id: &str,
    card_id: &str,
) -> Result<Option<sqlx::sqlite::SqliteRow>, String> {
    let row = sqlx::query("SELECT * FROM cards WHERE id = ? AND project_id = ?")
        .bind(card_id)
        .bind(project_id)
        .fetch_optional(pool)
        .await
        .map_err(|err| err.to_string())?;
    if row.is_some() {
        return Ok(row);
    }
    sqlx::query(
        "SELECT * FROM cards WHERE project_id = ? AND upper(ticket_key) = upper(?)",
    )
    .bind(project_id)
    .bind(card_id)
    .fetch_optional(pool)
    .await
    .map_err(|err| err.to_string())
}

fn action_str<'a>(action: &'a Value, key: &str) -> Option<&'a str> {
    action.get(key).and_then(Value::as_str)
}

/// Normalized `op` of an action, shared by live application and the
/// durable-turn idempotency ledger.
fn action_op(action: &Value) -> String {
    action_str(action, "op")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

fn action_str_first<'a>(action: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(value) = action_str(action, key) {
            if !value.trim().is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn action_error(op: &str, message: impl Into<String>) -> Value {
    json!({ "op": op, "status": "error", "error": message.into() })
}

async fn apply_create_card_action(
    state: &AppState,
    project_id: &str,
    user_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let title = action_str(action, "title")
        .unwrap_or_default()
        .trim()
        .to_owned();
    if title.is_empty() {
        return Err("title is required".to_owned());
    }
    let ident = action_str_first(
        action,
        &["list_kind", "list", "list_name", "kind", "list_id", "to"],
    )
    .unwrap_or_default();
    let (list_id, _kind) = resolve_chat_list(&state.pool, project_id, ident)
        .await
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "list not found".to_owned())?;
    let description = action_str(action, "description")
        .unwrap_or_default()
        .to_owned();
    let priority = action_str(action, "priority")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "medium".to_owned());
    let labels = match action.get("labels") {
        Some(value) if !value.is_null() => value.to_string(),
        _ => "[]".to_owned(),
    };
    let card_model = resolve_card_model(action, CardModelSelection::default())?;
    let pinned_input = parse_pinned_agent_input(action)?;
    let pinned_agent_id = resolve_created_card_pin(state, project_id, pinned_input)
        .await
        .map_err(|err| err.to_string())?;
    let position = chat_max_position(&state.pool, &list_id).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let (ticket_seq, ticket_key) = allocate_ticket_key(&state.pool, project_id)
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query(
        "INSERT INTO cards \
         (id, project_id, list_id, title, description, priority, labels, position, \
          pinned_agent_id, agent_id, session_id, worktree_dir, branch, attempts, last_error, \
          created_by, created_at, updated_at, ticket_seq, ticket_key, \
          model_provider_id, model_id, model_variant) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, NULL, 0, NULL, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(project_id)
    .bind(&list_id)
    .bind(&title)
    .bind(&description)
    .bind(&priority)
    .bind(&labels)
    .bind(position)
    .bind(&pinned_agent_id)
    .bind(user_id)
    .bind(&now)
    .bind(&now)
    .bind(ticket_seq)
    .bind(&ticket_key)
    .bind(&card_model.provider_id)
    .bind(&card_model.model_id)
    .bind(&card_model.variant)
    .execute(&state.pool)
    .await
    .map_err(|err| err.to_string())?;
    Ok(json!({
        "op": "create_card",
        "status": "ok",
        "card_id": id,
        "title": title,
    }))
}

async fn apply_update_card_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let card_id = action_str_first(action, &["card_id", "id", "ticket_key"])
        .ok_or_else(|| "card_id is required".to_owned())?
        .trim()
        .to_owned();
    let row = fetch_card_in_project(&state.pool, project_id, &card_id)
        .await?
        .ok_or_else(|| "card not found".to_owned())?;
    let card_id: String = row.get("id");
    let mut title: String = row.get("title");
    let mut description: String = row.get("description");
    let mut priority: String = row.get("priority");
    let mut labels: String = row.get("labels");
    let mut list_id: String = row.get("list_id");
    let old_list_id = list_id.clone();
    let old_session_seen_active: i64 = row
        .try_get::<Option<i64>, _>("session_seen_active")
        .ok()
        .flatten()
        .unwrap_or(0);
    let mut position: f64 = row.get("position");
    let mut position_dirty = false;

    if let Some(value) = action.get("title") {
        if value.is_null() {
            // ignore null title
        } else if let Some(text) = value.as_str() {
            let new_title = text.trim().to_owned();
            if new_title.is_empty() {
                return Err("title must not be empty".to_owned());
            }
            title = new_title;
        } else {
            return Err("title must be a string".to_owned());
        }
    }
    if let Some(value) = action.get("description") {
        if let Some(text) = value.as_str() {
            description = text.to_owned();
        } else if value.is_null() {
            description = String::new();
        } else {
            return Err("description must be a string".to_owned());
        }
    }
    if let Some(value) = action.get("priority") {
        if let Some(text) = value.as_str() {
            if !text.trim().is_empty() {
                priority = text.trim().to_owned();
            }
        } else if !value.is_null() {
            return Err("priority must be a string".to_owned());
        }
    }
    if let Some(value) = action.get("labels") {
        if value.is_null() {
            labels = "[]".to_owned();
        } else {
            labels = value.to_string();
        }
    }
    if let Some(ident) = action_str_first(
        action,
        &["list_kind", "list", "list_name", "kind", "to", "list_id"],
    ) {
        let (new_list_id, _kind) = resolve_chat_list(&state.pool, project_id, ident)
            .await
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "list not found".to_owned())?;
        if new_list_id != list_id {
            position = chat_max_position(&state.pool, &new_list_id).await?;
            position_dirty = true;
        }
        list_id = new_list_id;
    }
    if let Some(value) = action.get("position") {
        if let Some(number) = value.as_f64() {
            position = number;
            position_dirty = true;
        }
    }
    let _ = position_dirty;
    let old_card_model = card_model_from_row(&row);
    let card_model = resolve_card_model(action, old_card_model.clone())?;

    // Landing-pill fields ride along on update_card too (the
    // orchestrator naturally emits
    // `update_card{landing_status:"landed", landing_commit:...}` after
    // a failed automatic landing that landed in another commit).
    let current_landing_status: Option<String> = row
        .try_get::<Option<String>, _>("landing_status")
        .ok()
        .flatten();
    let mut landing_status: Option<String> = current_landing_status.clone();
    let mut landing_commit: Option<String> = row
        .try_get::<Option<String>, _>("landing_commit")
        .ok()
        .flatten();
    let mut landing_branch: Option<String> = row
        .try_get::<Option<String>, _>("landing_branch")
        .ok()
        .flatten();
    let mut permission_pending: i64 = row
        .try_get::<Option<i64>, _>("permission_pending")
        .ok()
        .flatten()
        .unwrap_or(0);
    let mut permission_request_id: Option<String> = row
        .try_get::<Option<String>, _>("permission_request_id")
        .ok()
        .flatten();
    let landing_present = action.get("landing_status").is_some()
        || ["landing_commit", "commit", "commit_hash"]
            .iter()
            .any(|k| action.get(*k).is_some())
        || ["landing_branch", "branch"]
            .iter()
            .any(|k| action.get(*k).is_some());
    if landing_present {
        if current_landing_status.as_deref() == Some("landing") {
            return Err("landing in progress".to_owned());
        }
        if let Some(value) = action.get("landing_status") {
            landing_status = parse_landing_status_field(value)?;
        }
        if let Some(value) = landing_text_clear_from_action(
            action,
            &["landing_commit", "commit", "commit_hash"],
            "landing_commit",
        )? {
            landing_commit = value;
        }
        if let Some(value) =
            landing_text_clear_from_action(action, &["landing_branch", "branch"], "landing_branch")?
        {
            landing_branch = value;
        }
    }
    let landed_transition = landing_present
        && landing_status.as_deref() == Some("landed")
        && current_landing_status.as_deref() != Some("landed");
    if landed_transition {
        post_outcome_comment(
            &state.pool,
            &card_id,
            &landed_comment_body(
                &landing_commit,
                &landing_branch,
                landing_reason_from(action).as_deref(),
            ),
        )
        .await;
    } else if landing_present
        && landing_status.as_deref() == Some("failed")
        && current_landing_status.as_deref() != Some("failed")
    {
        post_outcome_comment(
            &state.pool,
            &card_id,
            &landing_failed_comment_body(landing_reason_from(action).as_deref()),
        )
        .await;
    }
    if landing_present && landing_status.as_deref() == Some("landed") {
        // Landed wins over any list move in the same action.
        list_id = done_list_id(&state.pool, project_id).await?;
        permission_pending = 0;
        permission_request_id = None;
    }

    // Seen-active is per in_progress residency (see update_card):
    // entering/leaving In Progress resets it.
    let kind_of = |pool: &sqlx::SqlitePool, id: &str| {
        let pool = pool.clone();
        let id = id.to_owned();
        async move {
            sqlx::query_scalar::<_, String>("SELECT kind FROM lists WHERE id = ?")
                .bind(id)
                .fetch_optional(&pool)
                .await
                .map_err(|err| err.to_string())
        }
    };
    let old_kind = kind_of(&state.pool, &old_list_id).await?;
    let new_kind = kind_of(&state.pool, &list_id).await?;
    let session_seen_active = if (old_kind.as_deref() == Some("in_progress"))
        != (new_kind.as_deref() == Some("in_progress"))
    {
        0
    } else {
        old_session_seen_active
    };

    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET title = ?, description = ?, priority = ?, labels = ?, \
         list_id = ?, position = ?, updated_at = ?, \
         model_provider_id = ?, model_id = ?, model_variant = ?, \
         landing_status = ?, landing_commit = ?, landing_branch = ?, \
         permission_pending = ?, permission_request_id = ?, \
         session_seen_active = ? \
         WHERE id = ? AND project_id = ?",
    )
    .bind(&title)
    .bind(&description)
    .bind(&priority)
    .bind(&labels)
    .bind(&list_id)
    .bind(position)
    .bind(&now)
    .bind(&card_model.provider_id)
    .bind(&card_model.model_id)
    .bind(&card_model.variant)
    .bind(&landing_status)
    .bind(&landing_commit)
    .bind(&landing_branch)
    .bind(permission_pending)
    .bind(&permission_request_id)
    .bind(session_seen_active)
    .bind(&card_id)
    .bind(project_id)
    .execute(&state.pool)
    .await
    .map_err(|err| err.to_string())?;
    reset_card_review_generation(
        &state.pool,
        &card_id,
        old_kind.as_deref() != Some("review") && new_kind.as_deref() == Some("review"),
        old_kind.as_deref() == Some("review") && new_kind.as_deref() != Some("review"),
    )
    .await
    .map_err(|err| err.to_string())?;
    // Model change on a pending/blocked card, or a Blocked -> Ready move
    // via update_card, abandons the old session (mirrors patch_card).
    {
        let old_session: Option<String> = row
            .try_get::<Option<String>, _>("session_id")
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty());
        let blocked_to_ready =
            old_kind.as_deref() == Some("blocked") && new_kind.as_deref() == Some("ready");
        let model_abandon = card_model != old_card_model
            && card_is_pending_or_blocked(
                old_kind.as_deref(),
                old_session.as_deref(),
                old_session_seen_active,
            );
        if (blocked_to_ready || model_abandon) && landing_status.as_deref() != Some("landed") {
            if let Some(old_session) = old_session.as_deref() {
                let reason = if blocked_to_ready {
                    "moved from Blocked back to Ready"
                } else {
                    "ticket model changed while pending acceptance or Blocked"
                };
                abandon_card_session(state, &card_id, old_session, reason).await;
            }
        }
    }
    if landing_present && landing_status.as_deref() == Some("landed") {
        revoke_api_tokens_for_card_best_effort(&state.pool, &card_id).await;
    }
    let mut entry = json!({
        "op": "update_card",
        "status": "ok",
        "card_id": card_id,
        "title": title,
    });
    if landing_present {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert(
                "landing_status".to_owned(),
                landing_status.map(Value::String).unwrap_or(Value::Null),
            );
            obj.insert(
                "landing_commit".to_owned(),
                landing_commit.map(Value::String).unwrap_or(Value::Null),
            );
            obj.insert(
                "landing_branch".to_owned(),
                landing_branch.map(Value::String).unwrap_or(Value::Null),
            );
        }
    }
    Ok(entry)
}

async fn apply_move_card_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let card_id = action_str_first(action, &["card_id", "id", "ticket_key"])
        .ok_or_else(|| "card_id is required".to_owned())?
        .trim()
        .to_owned();
    let _row = fetch_card_in_project(&state.pool, project_id, &card_id)
        .await?
        .ok_or_else(|| "card not found".to_owned())?;
    let card_id: String = _row.get("id");
    let ident = action_str_first(
        action,
        &["to", "list_kind", "list", "list_name", "kind", "list_id"],
    )
    .ok_or_else(|| "target list is required".to_owned())?;
    let (list_id, kind) = resolve_chat_list(&state.pool, project_id, ident)
        .await
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "list not found".to_owned())?;
    let position = chat_max_position(&state.pool, &list_id).await?;
    // Seen-active is per in_progress residency: entering/leaving
    // In Progress via a coordinator move resets it.
    let old_list_id: String = _row.get("list_id");
    let old_kind: Option<String> =
        sqlx::query_scalar::<_, String>("SELECT kind FROM lists WHERE id = ?")
            .bind(&old_list_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|err| err.to_string())?;
    let reset_seen_active: i64 =
        i64::from((old_kind.as_deref() == Some("in_progress")) != (kind.as_str() == "in_progress"));
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET list_id = ?, position = ?, \
         session_seen_active = CASE WHEN ? != 0 THEN 0 ELSE session_seen_active END, \
         updated_at = ? WHERE id = ? AND project_id = ?",
    )
    .bind(&list_id)
    .bind(position)
    .bind(reset_seen_active)
    .bind(&now)
    .bind(&card_id)
    .bind(project_id)
    .execute(&state.pool)
    .await
    .map_err(|err| err.to_string())?;
    reset_card_review_generation(
        &state.pool,
        &card_id,
        old_kind.as_deref() != Some("review") && kind == "review",
        old_kind.as_deref() == Some("review") && kind != "review",
    )
    .await
    .map_err(|err| err.to_string())?;
    // Drag-retry via coordinator: Blocked -> Ready abandons the dead
    // session so the next tick redispatches instead of bouncing back.
    let abandoned_session = if old_kind.as_deref() == Some("blocked") && kind == "ready" {
        let old_session: Option<String> = _row
            .try_get::<Option<String>, _>("session_id")
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty());
        if let Some(old_session) = old_session.as_deref() {
            abandon_card_session(state, &card_id, old_session, "moved from Blocked back to Ready")
                .await;
            Some(old_session.to_owned())
        } else {
            None
        }
    } else {
        None
    };
    Ok(json!({
        "op": "move_card",
        "status": "ok",
        "card_id": card_id,
        "to": kind,
        "abandoned_session_id": abandoned_session,
    }))
}

async fn apply_assign_agent_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let card_id = action_str_first(action, &["card_id", "id", "ticket_key"])
        .ok_or_else(|| "card_id is required".to_owned())?
        .trim()
        .to_owned();
    let _row = fetch_card_in_project(&state.pool, project_id, &card_id)
        .await?
        .ok_or_else(|| "card not found".to_owned())?;
    let card_id: String = _row.get("id");
    let old_pinned_agent_id: Option<String> = _row
        .try_get::<Option<String>, _>("pinned_agent_id")
        .ok()
        .flatten();
    let old_session_id: Option<String> = _row
        .try_get::<Option<String>, _>("session_id")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let old_seen_active: i64 = _row
        .try_get::<Option<i64>, _>("session_seen_active")
        .ok()
        .flatten()
        .unwrap_or(0);
    let old_kind: Option<String> = card_list_kind(
        &state.pool,
        &_row.get::<String, _>("list_id"),
    )
    .await
    .map_err(|err| format!("{err:?}"))?;
    let slug_or_id = action_str_first(action, &["agent_slug", "slug", "agent", "agent_id"])
        .ok_or_else(|| "agent not found".to_owned())?
        .trim()
        .to_owned();
    sync_project_agent_files_best_effort(state, project_id).await;
    let agent_id: Option<String> =
        sqlx::query_scalar("SELECT id FROM agents WHERE project_id = ? AND slug = ?")
            .bind(project_id)
            .bind(&slug_or_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|err| err.to_string())?;
    let agent_id = match agent_id {
        Some(id) => id,
        None => {
            let by_id: Option<String> =
                sqlx::query_scalar("SELECT id FROM agents WHERE project_id = ? AND id = ?")
                    .bind(project_id)
                    .bind(&slug_or_id)
                    .fetch_optional(&state.pool)
                    .await
                    .map_err(|err| err.to_string())?;
            match by_id {
                Some(id) => id,
                None => materialize_opencode_agent(state, project_id, &slug_or_id)
                    .await
                    .map_err(|_| "agent not found".to_owned())?,
            }
        }
    };
    // A disabled pin would be silently ignored at dispatch; reject it the
    // same way PATCH /api/cards/{id} does.
    let enabled: Option<i64> = sqlx::query_scalar("SELECT enabled FROM agents WHERE id = ?")
        .bind(&agent_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|err| err.to_string())?;
    if enabled == Some(0) {
        return Err("agent is disabled".to_owned());
    }
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET pinned_agent_id = ?, updated_at = ? WHERE id = ? AND project_id = ?",
    )
    .bind(&agent_id)
    .bind(&now)
    .bind(&card_id)
    .bind(project_id)
    .execute(&state.pool)
    .await
    .map_err(|err| err.to_string())?;
    // Re-pinning a pending-acceptance / Blocked card abandons the old
    // session so the next tick redispatches with the new pin (mirrors
    // patch_card).
    let abandoned_session = if old_pinned_agent_id.as_deref() != Some(agent_id.as_str())
        && card_is_pending_or_blocked(old_kind.as_deref(), old_session_id.as_deref(), old_seen_active)
    {
        if let Some(old_session) = old_session_id.as_deref() {
            abandon_card_session(
                state,
                &card_id,
                old_session,
                "agent pin changed while pending acceptance or Blocked",
            )
            .await;
            Some(old_session.to_owned())
        } else {
            None
        }
    } else {
        None
    };
    Ok(json!({
        "op": "assign_agent",
        "status": "ok",
        "card_id": card_id,
        "agent_id": agent_id,
        "agent_slug": slug_or_id,
        "abandoned_session_id": abandoned_session,
    }))
}

/// Pick a model for a ticket (the chat counterpart of `assign_agent`):
/// `assign_model{card_id, provider_id, model_id, variant?}` or
/// `assign_model{card_id, model:"provider/model#variant"}`. Null/empty
/// values clear the pick, falling back to the agent's model on dispatch.
async fn apply_assign_model_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let card_id = action_str_first(action, &["card_id", "id"])
        .ok_or_else(|| "card_id is required".to_owned())?
        .trim()
        .to_owned();
    let row = fetch_card_in_project(&state.pool, project_id, &card_id)
        .await?
        .ok_or_else(|| "card not found".to_owned())?;
    let old_model = card_model_from_row(&row);
    let old_session_id: Option<String> = row
        .try_get::<Option<String>, _>("session_id")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let old_seen_active: i64 = row
        .try_get::<Option<i64>, _>("session_seen_active")
        .ok()
        .flatten()
        .unwrap_or(0);
    let old_kind: Option<String> = card_list_kind(&state.pool, &row.get::<String, _>("list_id"))
        .await
        .map_err(|err| format!("{err:?}"))?;
    let card_model = resolve_card_model(action, old_model.clone())?;
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET model_provider_id = ?, model_id = ?, model_variant = ?, \
         updated_at = ? WHERE id = ? AND project_id = ?",
    )
    .bind(&card_model.provider_id)
    .bind(&card_model.model_id)
    .bind(&card_model.variant)
    .bind(&now)
    .bind(&card_id)
    .bind(project_id)
    .execute(&state.pool)
    .await
    .map_err(|err| err.to_string())?;
    let abandoned_session = if card_model != old_model
        && card_is_pending_or_blocked(old_kind.as_deref(), old_session_id.as_deref(), old_seen_active)
    {
        if let Some(old_session) = old_session_id.as_deref() {
            abandon_card_session(
                state,
                &card_id,
                old_session,
                "ticket model changed while pending acceptance or Blocked",
            )
            .await;
            Some(old_session.to_owned())
        } else {
            None
        }
    } else {
        None
    };
    Ok(json!({
        "op": "assign_model",
        "status": "ok",
        "card_id": card_id,
        "provider_id": card_model.provider_id,
        "model_provider_id": card_model.provider_id,
        "model_id": card_model.model_id,
        "variant": card_model.variant,
        "model_variant": card_model.variant,
        "abandoned_session_id": abandoned_session,
    }))
}

/// `restart_card{card_id, reason?, force?}`: coordinator judgement
/// fallback for a provably stuck card (Ready-pending-acceptance with a
/// session that never started, or Blocked with a dead session). Clears
/// the pin and ticket model back to the default build agent's model,
/// abandons the old session, moves the card to Ready and posts an
/// explanation comment, so the next tick redispatches without the user
/// hunting for hidden actions. Repeated failures (attempts >= 3) require
/// an explicit `force:true` (the coordinator should ask the user first
/// when the cause is ambiguous or repeats).
async fn apply_restart_card_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let card_id = action_str_first(action, &["card_id", "id", "ticket_key"])
        .ok_or_else(|| "card_id is required".to_owned())?
        .trim()
        .to_owned();
    let row = fetch_card_in_project(&state.pool, project_id, &card_id)
        .await?
        .ok_or_else(|| "card not found".to_owned())?;
    let card_id: String = row.get("id");
    let old_kind: Option<String> =
        card_list_kind(&state.pool, &row.get::<String, _>("list_id"))
            .await
            .map_err(|err| format!("{err:?}"))?;
    let old_session_id: Option<String> = row
        .try_get::<Option<String>, _>("session_id")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let old_seen_active: i64 = row
        .try_get::<Option<i64>, _>("session_seen_active")
        .ok()
        .flatten()
        .unwrap_or(0);
    let attempts: i64 = row.try_get::<Option<i64>, _>("attempts").ok().flatten().unwrap_or(0);
    if !card_is_pending_or_blocked(old_kind.as_deref(), old_session_id.as_deref(), old_seen_active) {
        return Err(
            "card is not stuck in pending acceptance or Blocked; restart_card only recovers a dispatched-but-never-started (pending acceptance) or Blocked card"
                .to_owned(),
        );
    }
    let force = action.get("force").and_then(Value::as_bool).unwrap_or(false);
    if attempts >= 3 && !force {
        return Err(format!(
            "card has already been attempted {attempts} times; ask the user before restarting again, or pass force:true"
        ));
    }
    let reason = action_str_first(action, &["reason", "explanation"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            "coordinator recovery: dispatched session never started / produced no output"
                .to_owned()
        });
    // Clear pin + ticket model to the default build agent and move to
    // Ready (appended), then abandon the old session.
    let ready_id = list_id_for_kind(&state.pool, project_id, "ready")
        .await
        .map_err(|err| format!("{err:?}"))?
        .ok_or_else(|| "ready list not found".to_owned())?;
    let position = chat_max_position(&state.pool, &ready_id).await?;
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE cards SET list_id = ?, position = ?, pinned_agent_id = NULL, \
         model_provider_id = NULL, model_id = NULL, model_variant = NULL, \
         agent_id = NULL, agent_slug = NULL, updated_at = ? \
         WHERE id = ? AND project_id = ?",
    )
    .bind(&ready_id)
    .bind(position)
    .bind(&now)
    .bind(&card_id)
    .bind(project_id)
    .execute(&state.pool)
    .await
    .map_err(|err| err.to_string())?;
    reset_card_review_generation(
        &state.pool,
        &card_id,
        false,
        old_kind.as_deref() == Some("review"),
    )
    .await
    .map_err(|err| err.to_string())?;
    let abandoned_session = old_session_id.clone();
    if let Some(old_session) = old_session_id.as_deref() {
        abandon_card_session(
            state,
            &card_id,
            old_session,
            &format!(
                "coordinator restart: cleared pin/model to the default build agent and abandoned the stuck session ({reason})"
            ),
        )
        .await;
    } else {
        // Blocked with no session: still clear the error so it dispatches.
        let _ = sqlx::query(
            "UPDATE cards SET last_error = NULL, session_seen_active = 0, updated_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(&card_id)
        .execute(&state.pool)
        .await;
        post_outcome_comment(
            &state.pool,
            &card_id,
            &format!(
                "Coordinator restart: cleared pin/model to the default build agent ({reason}); the card will be redispatched on the next coordinator tick."
            ),
        )
        .await;
    }
    publish_board_changed(state, project_id, Some(&card_id));
    Ok(json!({
        "op": "restart_card",
        "status": "ok",
        "card_id": card_id,
        "to": "ready",
        "abandoned_session_id": abandoned_session,
        "cleared_pin": true,
        "cleared_model": true,
        "reason": reason,
    }))
}

/// Explicit `send_to_agent` flag from an `add_comment` action: `Some(true)`
/// requests delivery to the card session, `Some(false)` is an explicitly
/// human-facing (unsent) comment, and `None` leaves the default behaviour
/// (auto-send only to an in-progress card with a live session) in charge.
fn add_comment_send_flag(action: &Value) -> Result<Option<bool>, String> {
    for key in ["send_to_agent", "deliver_to_agent"] {
        let Some(value) = action.get(key) else {
            continue;
        };
        if let Some(flag) = value.as_bool() {
            return Ok(Some(flag));
        }
        if let Some(text) = value.as_str() {
            return match text.trim().to_ascii_lowercase().as_str() {
                "true" => Ok(Some(true)),
                "false" => Ok(Some(false)),
                _ => Err(format!("{key} must be a boolean")),
            };
        }
        return Err(format!("{key} must be a boolean"));
    }
    Ok(None)
}

async fn apply_add_comment_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let card_id = action_str_first(action, &["card_id", "id", "ticket_key"])
        .ok_or_else(|| "card_id is required".to_owned())?
        .trim()
        .to_owned();
    let row = fetch_card_in_project(&state.pool, project_id, &card_id)
        .await?
        .ok_or_else(|| "card not found".to_owned())?;
    let card_id: String = row.get("id");
    let list_id: String = row.get("list_id");
    let session_id: Option<String> = row.get("session_id");
    let agent_slug: Option<String> = row.get("agent_slug");
    let body = action_str(action, "body")
        .unwrap_or_default()
        .trim()
        .to_owned();
    if body.is_empty() {
        return Err("body is required".to_owned());
    }
    let id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    // Coordinator board-actions are generated by the coordinator, not the
    // acting human: author_id stays NULL and author_name "Coordinator", like
    // other coordinator-authored card comments.
    sqlx::query(
        "INSERT INTO card_comments \
         (id, card_id, author_id, author_name, body, sent_to_agent, sent_at, created_at) \
         VALUES (?, ?, NULL, 'Coordinator', ?, 0, NULL, ?)",
    )
    .bind(&id)
    .bind(&card_id)
    .bind(&body)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(|err| err.to_string())?;

    // Delivery to the active card session, mirroring the manual
    // `send_card_comment_to_agent` path (fresh board token, pending
    // attachments, `Card comment from <author>:` prompt). An explicit
    // `send_to_agent: false` is the intentional human-facing/unsent case;
    // with no flag, only an in-progress card with a session auto-sends,
    // while an explicit `true` may also deliver from ready-with-session
    // or review (review moves back to in_progress, as the manual path).
    let explicit = add_comment_send_flag(action)?;
    let kind = card_list_kind(&state.pool, &list_id)
        .await
        .map_err(|(_, Json(err))| err.to_string())?;
    let session_id = session_id.filter(|s| !s.trim().is_empty());
    let send_eligible = session_id.is_some()
        && matches!(
            kind.as_deref(),
            Some("in_progress") | Some("review") | Some("ready")
        );
    let want_send = match explicit {
        Some(flag) => flag,
        None => kind.as_deref() == Some("in_progress") && session_id.is_some(),
    };
    let mut sent_to_agent = false;
    if want_send {
        if !send_eligible {
            return Err(
                "send_to_agent requested but the card has no active session to deliver to"
                    .to_owned(),
            );
        }
        let session_id = session_id.expect("send_eligible implies a session");
        let fresh_token = mint_api_token(
            &state.pool,
            project_id,
            Some(&card_id),
            Some(&session_id),
            agent_slug.as_deref(),
        )
        .await
        .map_err(|err| err.to_string())?;
        let (attachments_section, unsent_attachment_ids) =
            pending_attachments_prompt(state, &fresh_token, &card_id)
                .await
                .map_err(|(_, Json(err))| err.to_string())?;
        let prompt_text = format!(
            "Card comment from Coordinator:\n{}\n\nPlease take this into account.{}{}",
            body,
            attachments_section,
            board_cli_section(state, &fresh_token, &card_id, project_id)
        );
        state
            .oc_post(
                &format!("/api/session/{session_id}/prompt"),
                &json!({ "text": prompt_text }),
            )
            .await?;
        mark_comments_sent(&state.pool, std::slice::from_ref(&id))
            .await
            .map_err(|(_, Json(err))| err.to_string())?;
        mark_attachments_sent(&state.pool, &unsent_attachment_ids)
            .await
            .map_err(|(_, Json(err))| err.to_string())?;
        sent_to_agent = true;
        if kind.as_deref() == Some("review") {
            let in_progress_id = list_id_for_kind(&state.pool, project_id, "in_progress")
                .await
                .map_err(|(_, Json(err))| err.to_string())?
                .ok_or_else(|| "in_progress list missing".to_owned())?;
            sqlx::query(
                "UPDATE cards SET list_id = ?, session_seen_active = 0, \
                 review_status = NULL, review_verdict = NULL, review_feedback = NULL, \
                 review_error = NULL, updated_at = ? WHERE id = ?",
            )
            .bind(&in_progress_id)
            .bind(Utc::now().to_rfc3339())
            .bind(&card_id)
            .execute(&state.pool)
            .await
            .map_err(|err| err.to_string())?;
        }
        publish_board_changed(state, project_id, Some(&card_id));
    }
    Ok(json!({
        "op": "add_comment",
        "status": "ok",
        "card_id": card_id,
        "comment_id": id,
        "sent_to_agent": sent_to_agent,
    }))
}

async fn apply_delete_card_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let card_id = action_str_first(action, &["card_id", "id", "ticket_key"])
        .ok_or_else(|| "card_id is required".to_owned())?
        .trim()
        .to_owned();
    let _row = fetch_card_in_project(&state.pool, project_id, &card_id)
        .await?
        .ok_or_else(|| "card not found".to_owned())?;
    let card_id: String = _row.get("id");
    sqlx::query("DELETE FROM cards WHERE id = ? AND project_id = ?")
        .bind(&card_id)
        .bind(project_id)
        .execute(&state.pool)
        .await
        .map_err(|err| err.to_string())?;
    Ok(json!({
        "op": "delete_card",
        "status": "ok",
        "card_id": card_id,
    }))
}

/// Landing text field (`landing_commit`/`branch`) from a chat action
/// for `mark_landed`: the first present alias wins, and absent/null/
/// empty values keep the stored value (a bare mark-landed must not
/// wipe a previously recorded commit). Non-string values are an error.
fn landing_text_keep_from_action(
    action: &Value,
    keys: &[&str],
    field: &str,
) -> Result<Option<String>, String> {
    for key in keys {
        if let Some(value) = action.get(*key) {
            if value.is_null() {
                return Ok(None);
            }
            let Some(text) = value.as_str() else {
                return Err(format!("{field} must be a string"));
            };
            let trimmed = text.trim();
            return Ok(if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            });
        }
    }
    Ok(None)
}

/// Landing text field from a chat action where an explicit null/empty
/// clears the stored value (the `update_landing_status` semantics).
fn landing_text_clear_from_action(
    action: &Value,
    keys: &[&str],
    field: &str,
) -> Result<Option<Option<String>>, String> {
    for key in keys {
        if let Some(value) = action.get(*key) {
            return parse_landing_text_field(value, field);
        }
    }
    Ok(None)
}

/// `mark_landed{card_id, landing_commit?, landing_branch?, reason?}`:
/// the orchestrator recording that automatic landing failed but the
/// work actually landed in another commit (merged/cherry-picked by
/// hand). Flips the pill to Landed, records the commit/branch and
/// moves the card to Done (see `apply_landing_update`).
async fn apply_mark_landed_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let card_id = action_str_first(action, &["card_id", "id", "ticket_key"])
        .ok_or_else(|| "card_id is required".to_owned())?
        .trim()
        .to_owned();
    let commit = landing_text_keep_from_action(
        action,
        &["landing_commit", "commit", "commit_hash", "hash"],
        "landing_commit",
    )?;
    let branch =
        landing_text_keep_from_action(action, &["landing_branch", "branch"], "landing_branch")?;
    apply_landing_update(
        state,
        project_id,
        &card_id,
        Some(Some("landed".to_owned())),
        commit.map(Some),
        branch.map(Some),
        landing_reason_from(action),
        "mark_landed",
    )
    .await
}

/// `update_landing_status{card_id, landing_status, landing_commit?,
/// landing_branch?, reason?}`: generic landing-pill control for the
/// orchestrator (`landed` behaves like `mark_landed`; `failed` records
/// the failure pill in place; `null` clears the status).
async fn apply_update_landing_status_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
) -> Result<Value, String> {
    let card_id = action_str_first(action, &["card_id", "id", "ticket_key"])
        .ok_or_else(|| "card_id is required".to_owned())?
        .trim()
        .to_owned();
    let status_raw = ["landing_status", "status", "to"]
        .iter()
        .find_map(|key| action.get(*key));
    let status_update = match status_raw {
        Some(raw) => Some(parse_landing_status_field(raw)?),
        None => None,
    };
    let commit = landing_text_clear_from_action(
        action,
        &["landing_commit", "commit", "commit_hash", "hash"],
        "landing_commit",
    )?;
    let branch =
        landing_text_clear_from_action(action, &["landing_branch", "branch"], "landing_branch")?;
    apply_landing_update(
        state,
        project_id,
        &card_id,
        status_update,
        commit,
        branch,
        landing_reason_from(action),
        "update_landing_status",
    )
    .await
}

/// `update_project_settings` board action: edit the project's persisted
/// ticket-start and/or landing configuration. Accepts a full/nested
/// `{"ticket_start": {...}, "landing": {...}}` payload (or `"settings"`),
/// partial updates, and top-level flat field aliases. Explicit nulls
/// reset a section/field to the permissive defaults.
async fn apply_project_settings_action(
    state: &AppState,
    project_id: &str,
    action: &Value,
    scope: Option<&str>,
) -> Result<Value, String> {
    let existing = fetch_project_settings(&state.pool, project_id)
        .await
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "project not found".to_owned())?;
    let mut payload = action.as_object().cloned().unwrap_or_default();
    payload.remove("op");
    payload.remove("project_id");
    let patch = match scope {
        Some(section) => json!({ section: Value::Object(payload) }),
        None => Value::Object(payload),
    };
    let mut updated = apply_project_settings_patch(&existing, &patch)?;
    validate_project_default_agent(state, project_id, &updated.ticket_start.default_agent).await?;
    updated.acknowledged = true;
    updated.workflow_acknowledged = true;
    updated.workflow_prompted = true;
    if payload_mentions_review_settings(&patch) {
        updated.review_acknowledged = true;
        updated.review_prompted = true;
    }
    save_project_settings(&state.pool, project_id, &updated)
        .await
        .map_err(|err| err.to_string())?;
    publish_board_changed(state, project_id, None);
    let main_dir: Option<String> =
        sqlx::query_scalar("SELECT directory FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|err| err.to_string())?;
    let api = project_settings_api_json(Some(project_id), main_dir.as_deref(), &updated);
    Ok(json!({
        "op": action_op(action),
        "status": "ok",
        "project_id": project_id,
        "settings": api.get("settings").cloned().unwrap_or(Value::Null),
        "ticket_start": api.get("ticket_start").cloned().unwrap_or(Value::Null),
        "landing": api.get("landing").cloned().unwrap_or(Value::Null),
        "review": api.get("review").cloned().unwrap_or(Value::Null),
        "review": api.get("review").cloned().unwrap_or(Value::Null),
        "review_settings": api.get("review").cloned().unwrap_or(Value::Null),
        "review_setup": api.get("review_setup").cloned().unwrap_or(Value::Null),
        "landing_setup": api.get("landing_setup").cloned().unwrap_or(Value::Null),
        "review_setup": api.get("review_setup").cloned().unwrap_or(Value::Null),
    }))
}

/// `create_agent` board action: removed. Agent definitions live in
/// `.opencode/agents/*.md` files; the coordinator must tell the user to
/// create/edit that file instead of the board inventing one.
async fn apply_create_agent_action(
    _state: &AppState,
    _project_id: &str,
    _action: &Value,
) -> Result<Value, String> {
    Err(
        "agents are defined by .opencode/agents/*.md files; create or edit that file instead"
            .to_owned(),
    )
}

async fn apply_chat_action(
    state: &AppState,
    project_id: &str,
    user: &AuthUser,
    action: &Value,
) -> Value {
    let op = action_op(action);
    match op.as_str() {
        "create_card" => apply_create_card_action(state, project_id, &user.id, action)
            .await
            .unwrap_or_else(|err| action_error("create_card", err)),
        "update_card" => apply_update_card_action(state, project_id, action)
            .await
            .unwrap_or_else(|err| action_error("update_card", err)),
        "move_card" => apply_move_card_action(state, project_id, action)
            .await
            .unwrap_or_else(|err| action_error("move_card", err)),
        "assign_agent" => apply_assign_agent_action(state, project_id, action)
            .await
            .unwrap_or_else(|err| action_error("assign_agent", err)),
        "assign_model" => apply_assign_model_action(state, project_id, action)
            .await
            .unwrap_or_else(|err| action_error("assign_model", err)),
        "restart_card" | "recover_stuck_card" | "retry_card" => {
            apply_restart_card_action(state, project_id, action)
                .await
                .unwrap_or_else(|err| action_error("restart_card", err))
        }
        "add_comment" => apply_add_comment_action(state, project_id, action)
            .await
            .unwrap_or_else(|err| action_error("add_comment", err)),
        "delete_card" => apply_delete_card_action(state, project_id, action)
            .await
            .unwrap_or_else(|err| action_error("delete_card", err)),
        "create_agent" => apply_create_agent_action(state, project_id, action)
            .await
            .unwrap_or_else(|err| action_error("create_agent", err)),
        "mark_landed" => apply_mark_landed_action(state, project_id, action)
            .await
            .unwrap_or_else(|err| action_error("mark_landed", err)),
        "update_landing_status" | "set_landing_status" => {
            apply_update_landing_status_action(state, project_id, action)
                .await
                .unwrap_or_else(|err| action_error("update_landing_status", err))
        }
        "update_project_settings"
        | "set_project_settings"
        | "update_project_config"
        | "set_project_config"
        | "configure_project"
        | "update_settings" => apply_project_settings_action(state, project_id, action, None)
            .await
            .unwrap_or_else(|err| action_error(&op, err)),
        "update_landing_settings" | "set_landing_settings" | "configure_landing" => {
            apply_project_settings_action(state, project_id, action, Some("landing"))
                .await
                .unwrap_or_else(|err| action_error(&op, err))
        }
        "update_ticket_start" | "set_ticket_start" | "update_ticket_start_settings"
        | "configure_ticket_start" => {
            apply_project_settings_action(state, project_id, action, Some("ticket_start"))
                .await
                .unwrap_or_else(|err| action_error(&op, err))
        }
        "update_review_settings" | "set_review_settings" | "update_review" | "configure_review" => {
            apply_project_settings_action(state, project_id, action, Some("review"))
                .await
                .unwrap_or_else(|err| action_error(&op, err))
        }
        _ => {
            let message = if op == "unknown" {
                "unknown op (missing flat \"op\" field) — each action must be a flat object like \
                 {\"op\":\"create_card\",\"title\":\"...\",\"list_kind\":\"backlog\"}; never nest \
                 the operation name as a key ({\"create_card\":{...}}); re-emit the corrected \
                 board-actions block"
                    .to_owned()
            } else {
                format!(
                    "unknown op \"{op}\" — each action must be a flat object with an \"op\" field \
                     (e.g. {{\"op\":\"create_card\",\"title\":\"...\",\"list_kind\":\"backlog\"}}); \
                     re-emit the corrected board-actions block"
                )
            };
            action_error(&op, message)
        }
    }
}

const COORDINATOR_TURN_COLUMNS: &str =
    "id, project_id, coordinator_session_id, upstream_session_id, \
     user_message_id, baseline_json, status, reply_text, actions_json, error, attempts, \
     unchanged_polls, last_snapshot, updated_at";

/// Columns behind the turn JSON shape (`coordinator_turn_json`): shared by
/// the reload listing and the post-retry response so both expose the same
/// additive fields from the same row shape.
const COORDINATOR_TURN_JSON_COLUMNS: &str = "id, status, upstream_session_id, \
     coordinator_session_id, user_message_id, reply_text, actions_json, error, created_at, updated_at";

/// A persisted coordinator-chat turn: created before the upstream prompt
/// so a timed-out/disconnected capture can be reconciled later (see
/// `finalize_coordinator_turn` / `reconcile_coordinator_turns`).
struct CoordinatorTurn {
    id: String,
    project_id: String,
    coordinator_session_id: String,
    upstream_session_id: String,
    user_message_id: Option<String>,
    baseline: ReplyBaseline,
    status: String,
    reply_text: String,
    unchanged_polls: i64,
    last_snapshot: Option<String>,
    updated_at: String,
}

fn coordinator_turn_from_row(row: &sqlx::sqlite::SqliteRow) -> CoordinatorTurn {
    CoordinatorTurn {
        id: row.get("id"),
        project_id: row.get("project_id"),
        coordinator_session_id: row.get("coordinator_session_id"),
        upstream_session_id: row.get("upstream_session_id"),
        user_message_id: row
            .get::<Option<String>, _>("user_message_id")
            .filter(|s| !s.trim().is_empty()),
        baseline: ReplyBaseline::from_json(
            &serde_json::from_str::<Value>(&row.get::<String, _>("baseline_json"))
                .unwrap_or(Value::Null),
        ),
        status: row.get("status"),
        reply_text: row.get("reply_text"),
        unchanged_polls: row.get("unchanged_polls"),
        last_snapshot: row.get("last_snapshot"),
        updated_at: row.get("updated_at"),
    }
}

/// The JSON shape a durable turn exposes on reload and after retry.
fn coordinator_turn_json(row: &sqlx::sqlite::SqliteRow) -> Value {
    let actions_text: String = row.get("actions_json");
    let actions: Value = serde_json::from_str::<Value>(&actions_text)
        .ok()
        .filter(|v: &Value| v.is_array())
        .unwrap_or_else(|| json!([]));
    json!({
        "id": row.get::<String, _>("id"),
        "status": row.get::<String, _>("status"),
        "upstream_session_id": row.get::<String, _>("upstream_session_id"),
        "coordinator_session_id": row.get::<String, _>("coordinator_session_id"),
        "user_message_id": row.get::<Option<String>, _>("user_message_id"),
        "reply_text": row.get::<String, _>("reply_text"),
        "actions": actions,
        "error": row.get::<Option<String>, _>("error"),
        "created_at": row.get::<String, _>("created_at"),
        "updated_at": row.get::<String, _>("updated_at"),
    })
}

/// Durable admission id from an upstream prompt response. Real OpenCode
/// v2 admits prompts optimistically and echoes the client-minted message
/// id, but envelope/key naming varies across versions, so the same
/// tolerant lookup used for events applies here (`data`/`properties`
/// envelopes included).
fn coordinator_admission_id(value: &Value) -> Option<String> {
    lookup_event_string(
        value,
        &[
            "messageID",
            "messageId",
            "message_id",
            "inboxID",
            "inboxId",
            "inbox_id",
            "id",
        ],
    )
}

async fn fetch_coordinator_turn(
    state: &AppState,
    turn_id: &str,
) -> Result<Option<CoordinatorTurn>, (StatusCode, Json<Value>)> {
    let row = sqlx::query(&format!(
        "SELECT {COORDINATOR_TURN_COLUMNS} FROM coordinator_turns WHERE id = ?"
    ))
    .bind(turn_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(row.as_ref().map(coordinator_turn_from_row))
}

/// The human whose board-actions a turn applies (e.g. `create_card` owner).
/// Recovered from the turn's persisted user message so the reconciler (no
/// `AuthUser` in scope) applies actions exactly like the original send did.
async fn coordinator_turn_user(
    state: &AppState,
    user_message_id: Option<&str>,
) -> AuthUser {
    let mut user = AuthUser {
        id: String::new(),
        email: String::new(),
        name: "Coordinator".to_owned(),
        is_admin: false,
        token_hash: String::new(),
        api_token: None,
    };
    let Some(message_id) = user_message_id else {
        return user;
    };
    let row = sqlx::query("SELECT author_id, author_name FROM chat_messages WHERE id = ?")
        .bind(message_id)
        .fetch_optional(&state.pool)
        .await;
    if let Ok(Some(row)) = row {
        if let Some(id) = row.get::<Option<String>, _>("author_id") {
            user.id = id;
        }
        user.name = row.get::<String, _>("author_name");
    }
    user
}

struct FinalizedTurn {
    reply_text: String,
    actions: Vec<Value>,
}

/// Finalize a turn exactly once. The atomic claim (`status` -> `finalizing`
/// with a short lease) plus the `(turn_id, action_index)` primary key and
/// the unique `chat_messages.turn_id` make capture, timeout-reconcile and
/// retry paths idempotent: only the winning caller applies actions or
/// upserts the stored coordinator message.
async fn finalize_coordinator_turn(
    state: &AppState,
    turn_id: &str,
    raw_reply: &str,
    complete: bool,
    parts: &[Value],
) -> Result<Option<FinalizedTurn>, (StatusCode, Json<Value>)> {
    let now_dt = Utc::now();
    let now = now_dt.to_rfc3339();
    let lease_until = (now_dt + Duration::seconds(60)).to_rfc3339();
    let claimed = sqlx::query(
        "UPDATE coordinator_turns SET status = 'finalizing', lease_until = ?, updated_at = ? \
         WHERE id = ? AND status IN ('pending', 'partial', 'finalizing') \
         AND (lease_until IS NULL OR lease_until < ?)",
    )
    .bind(&lease_until)
    .bind(&now)
    .bind(turn_id)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    if claimed.rows_affected() != 1 {
        // Another path already owns or finished this turn: never apply
        // anything twice.
        return Ok(None);
    }
    let Some(turn) = fetch_coordinator_turn(state, turn_id).await? else {
        return Ok(None);
    };
    let user = coordinator_turn_user(state, turn.user_message_id.as_deref()).await;

    let (reply_text, parsed_actions) = parse_reply_actions(raw_reply);
    let mut actions: Vec<Value> = Vec::new();
    for (index, action) in parsed_actions.actions.iter().enumerate() {
        let op = action_op(action);
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO coordinator_turn_actions \
             (turn_id, action_index, op, result_json, applied_at) \
             VALUES (?, ?, ?, 'null', ?)",
        )
        .bind(turn_id)
        .bind(index as i64)
        .bind(&op)
        .bind(&now)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
        if inserted.rows_affected() == 1 {
            let entry = apply_chat_action(state, &turn.project_id, &user, action).await;
            let entry_json = serde_json::to_string(&entry).unwrap_or_else(|_| "null".to_owned());
            sqlx::query(
                "UPDATE coordinator_turn_actions SET result_json = ? \
                 WHERE turn_id = ? AND action_index = ?",
            )
            .bind(&entry_json)
            .bind(turn_id)
            .bind(index as i64)
            .execute(&state.pool)
            .await
            .map_err(internal_error)?;
            actions.push(entry);
        } else {
            let stored: Option<String> = sqlx::query_scalar(
                "SELECT result_json FROM coordinator_turn_actions \
                 WHERE turn_id = ? AND action_index = ?",
            )
            .bind(turn_id)
            .bind(index as i64)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal_error)?;
            actions.push(
                stored
                    .and_then(|stored| serde_json::from_str::<Value>(&stored).ok())
                    .unwrap_or(Value::Null),
            );
        }
    }
    if let Some(error) = parsed_actions.error {
        actions.push(json!({
            "op": "parse_block",
            "status": "error",
            "error": error,
        }));
    }
    let partial_error = if complete {
        None
    } else {
        Some(format!(
            "coordinator reply capture timed out after {}s without upstream progress (or past the overall capture bound); the captured reply may be incomplete and the upstream turn may still exist in the session transcript",
            state.chat_reply_timeout_secs
        ))
    };
    if let Some(error) = &partial_error {
        actions.push(json!({
            "op": "capture_timeout",
            "status": "error",
            "error": error,
        }));
    }
    let actions_json = serde_json::to_string(&actions).unwrap_or_else(|_| "[]".to_owned());

    // One coordinator message per turn: a later reconcile updates the
    // SAME message (same id/created_at) instead of duplicating it.
    let message_id = uuid::Uuid::new_v4().to_string();
    let parts_json = serde_json::to_string(&parts).unwrap_or_else(|_| "[]".to_owned());
    sqlx::query(
        "INSERT INTO chat_messages \
         (id, project_id, coordinator_session_id, role, author_id, author_name, body, actions_json, parts_json, created_at, turn_id) \
         VALUES (?, ?, ?, 'coordinator', NULL, 'Coordinator', ?, ?, ?, ?, ?) \
         ON CONFLICT(turn_id) DO UPDATE SET \
           body = excluded.body, actions_json = excluded.actions_json, \
           parts_json = excluded.parts_json",
    )
    .bind(&message_id)
    .bind(&turn.project_id)
    .bind(&turn.coordinator_session_id)
    .bind(&reply_text)
    .bind(&actions_json)
    .bind(&parts_json)
    .bind(&now)
    .bind(turn_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    sqlx::query(
        "UPDATE coordinator_turns SET reply_text = ?, actions_json = ?, error = ?, \
         status = ?, completed_at = ?, lease_until = NULL, updated_at = ? WHERE id = ?",
    )
    .bind(&reply_text)
    .bind(&actions_json)
    .bind(&partial_error)
    .bind(if complete { "completed" } else { "partial" })
    .bind(if complete { Some(now.clone()) } else { None })
    .bind(&now)
    .bind(turn_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    sqlx::query("UPDATE coordinator_chat_sessions SET updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(&turn.coordinator_session_id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;

    publish_json(
        state,
        json!({
            "type": "chat_message",
            "project_id": turn.project_id,
            "session_id": turn.upstream_session_id,
            "coordinator_session_id": turn.coordinator_session_id,
        }),
    );
    publish_board_changed(state, &turn.project_id, None);

    Ok(Some(FinalizedTurn {
        reply_text,
        actions,
    }))
}

/// Whether the upstream transcript shows this turn has reached a terminal
/// step (the same helpers the blocking capture loop uses). The newest step
/// must not still be in flight.
fn coordinator_transcript_terminal(
    value: &Value,
    baseline: &ReplyBaseline,
    active: Option<&HashSet<String>>,
    session_id: &str,
) -> bool {
    let newest_step = sorted_assistant_items(value).last().copied();
    // An active-set fetch can lag between steps, so leaving the active set
    // only counts as terminal once the newest step is no longer in flight
    // (the same guard `assistant_turn_terminal` applies to idle/stop).
    if newest_step.is_some_and(assistant_step_in_flight) {
        return false;
    }
    assistant_turn_terminal(newest_step, value, baseline)
        || matches!(active, Some(set) if !set.contains(session_id))
}

const DIRECT_SYNC_TURN_PREFIX: &str = "direct-sync:";

fn is_direct_sync_turn_id(id: &str) -> bool {
    id.starts_with(DIRECT_SYNC_TURN_PREFIX)
}

/// Deterministic turn id for a user message sent directly to the
/// coordinator's upstream session (Desktop/TUI/another client): the same
/// upstream user item always maps to the same durable turn, so polling or
/// ticking replays cannot duplicate stored messages or board-actions.
fn direct_sync_turn_id(
    upstream_session_id: &str,
    user_id: Option<&str>,
    created: Option<f64>,
    text: &str,
) -> String {
    let mut seed = String::new();
    seed.push_str("direct-sync-turn\0");
    seed.push_str(upstream_session_id);
    seed.push('\0');
    if let Some(id) = user_id.map(str::trim).filter(|id| !id.is_empty()) {
        seed.push_str("id\0");
        seed.push_str(id);
    } else {
        seed.push_str("content\0");
        if let Some(created) = created {
            seed.push_str(&created.to_bits().to_string());
        }
        seed.push('\0');
        seed.push_str(text);
    }
    format!("{DIRECT_SYNC_TURN_PREFIX}{}", sha256_hex(seed.as_bytes()))
}

fn upstream_user_text_matches_board_message(user_text: &str, body: &str) -> bool {
    let body = body.trim();
    if body.is_empty() {
        return false;
    }
    if user_text.trim() == body {
        return true;
    }
    let user_trim = user_text.trim_end();
    if let Some(prefix) = user_trim.strip_suffix(body) {
        if prefix.trim_end().ends_with("User message:") {
            return true;
        }
    }
    false
}

struct UpstreamExchange<'a> {
    user: &'a Value,
    user_id: Option<String>,
    user_text: String,
    items: Vec<&'a Value>,
    assistant_items: Vec<&'a Value>,
    assistant_texts: Vec<String>,
    baseline: ReplyBaseline,
}

impl UpstreamExchange<'_> {
    fn joined_reply(&self) -> String {
        self.assistant_texts.join("\n")
    }
}

fn is_user_message_item(item: &Value) -> bool {
    item.get("role").and_then(Value::as_str) == Some("user")
        || item.get("type").and_then(Value::as_str) == Some("user")
}

/// Split an upstream transcript (oldest-first) into user-started exchanges.
/// Each exchange's baseline marks every item before its user message, so the
/// existing assistant-since/terminal helpers only see that exchange's reply.
fn upstream_exchanges(value: &Value) -> Vec<UpstreamExchange<'_>> {
    let ordered = sorted_message_items(value);
    let mut exchanges: Vec<UpstreamExchange<'_>> = Vec::new();
    let mut current: Option<UpstreamExchange<'_>> = None;
    for (index, item) in ordered.iter().copied().enumerate() {
        if is_user_message_item(item) {
            if let Some(exchange) = current.take() {
                exchanges.push(exchange);
            }
            let prefix_items: Vec<Value> = ordered[..index]
                .iter()
                .map(|prefix_item| (*prefix_item).clone())
                .collect();
            let baseline = ReplyBaseline::from_value(&Value::Array(prefix_items));
            let user_text = assistant_text_from_item(item).unwrap_or_default();
            let user_id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            current = Some(UpstreamExchange {
                user: item,
                user_id,
                user_text,
                items: vec![item],
                assistant_items: Vec::new(),
                assistant_texts: Vec::new(),
                baseline,
            });
            continue;
        }
        let Some(exchange) = current.as_mut() else {
            continue;
        };
        if is_assistant_item(item) {
            exchange.items.push(item);
            exchange.assistant_items.push(item);
            if let Some(text) = assistant_text_from_item(item) {
                if !text.trim().is_empty() {
                    exchange.assistant_texts.push(text);
                }
            }
        } else if item.get("type").and_then(Value::as_str) == Some("idle") {
            exchange.items.push(item);
        }
    }
    if let Some(exchange) = current {
        exchanges.push(exchange);
    }
    exchanges
}

fn exchange_parts(exchange: &UpstreamExchange<'_>) -> Vec<Value> {
    flattened_assistant_parts(exchange.assistant_items.iter().copied())
}

fn exchange_terminal(
    exchange: &UpstreamExchange<'_>,
    active: Option<&HashSet<String>>,
    session_id: &str,
) -> bool {
    let newest_step = exchange.assistant_items.last().copied();
    if newest_step.is_some_and(assistant_step_in_flight) {
        return false;
    }
    let has_idle = exchange
        .items
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("idle"));
    let finish_stop = newest_step
        .and_then(|item| item.get("finish"))
        .and_then(Value::as_str)
        == Some("stop");
    has_idle || finish_stop || matches!(active, Some(set) if !set.contains(session_id))
}

struct SyncTurnInfo {
    id: String,
    upstream_message_id: Option<String>,
    user_body: Option<String>,
    reply_bodies: Vec<String>,
    baseline: ReplyBaseline,
    status: String,
    direct: bool,
}

async fn load_sync_turns(
    state: &AppState,
    project_id: &str,
    local_session_id: &str,
    upstream_session_id: &str,
) -> Result<Vec<SyncTurnInfo>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT t.id AS id, t.upstream_message_id AS upstream_message_id, \
                t.baseline_json AS baseline_json, t.reply_text AS reply_text, \
                t.status AS status, \
                cm.body AS user_body, cc.body AS coordinator_body \
         FROM coordinator_turns t \
         LEFT JOIN chat_messages cm ON cm.id = t.user_message_id \
         LEFT JOIN chat_messages cc ON cc.turn_id = t.id \
         WHERE t.project_id = ? AND t.coordinator_session_id = ? \
           AND t.upstream_session_id = ? \
         ORDER BY t.created_at ASC, t.rowid ASC",
    )
    .bind(project_id)
    .bind(local_session_id)
    .bind(upstream_session_id)
    .fetch_all(&state.pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let id: String = row.get("id");
            let baseline_json: String = row.get("baseline_json");
            let baseline = ReplyBaseline::from_json(
                &serde_json::from_str::<Value>(&baseline_json).unwrap_or(Value::Null),
            );
            let reply_text: String = row.get("reply_text");
            let coordinator_body: Option<String> = row
                .try_get::<Option<String>, _>("coordinator_body")
                .ok()
                .flatten();
            let mut reply_bodies = Vec::new();
            if !reply_text.trim().is_empty() {
                reply_bodies.push(reply_text);
            }
            if let Some(body) = coordinator_body.filter(|body| !body.trim().is_empty()) {
                if !reply_bodies
                    .iter()
                    .any(|existing| existing.trim() == body.trim())
                {
                    reply_bodies.push(body);
                }
            }
            SyncTurnInfo {
                direct: is_direct_sync_turn_id(&id),
                id,
                upstream_message_id: row
                    .try_get::<Option<String>, _>("upstream_message_id")
                    .ok()
                    .flatten()
                    .filter(|id| !id.trim().is_empty()),
                user_body: row
                    .try_get::<Option<String>, _>("user_body")
                    .ok()
                    .flatten()
                    .filter(|body| !body.trim().is_empty()),
                reply_bodies,
                baseline,
                status: row.get("status"),
            }
        })
        .collect())
}

fn exchange_matches_board_turn(exchange: &UpstreamExchange<'_>, turn: &SyncTurnInfo) -> bool {
    if let (Some(group_id), Some(turn_id)) = (
        exchange.user_id.as_deref(),
        turn.upstream_message_id.as_deref(),
    ) {
        if group_id == turn_id {
            return true;
        }
    }
    if let Some(body) = turn.user_body.as_deref() {
        if upstream_user_text_matches_board_message(&exchange.user_text, body) {
            return true;
        }
    }
    let raw_reply = exchange.joined_reply();
    if !raw_reply.trim().is_empty() {
        let raw_trim = raw_reply.trim();
        if turn.reply_bodies.iter().any(|body| body.trim() == raw_trim) {
            return true;
        }
        let (stripped, _) = parse_reply_actions(&raw_reply);
        let stripped = stripped.trim();
        if !stripped.is_empty() && turn.reply_bodies.iter().any(|body| body.trim() == stripped) {
            return true;
        }
    }
    false
}

/// Best-effort active-session set (short timeout): `None` when the upstream
/// is unreachable or slow, so callers fall back to transcript terminal
/// markers instead of blocking.
async fn fetch_active_set(state: &AppState) -> Option<HashSet<String>> {
    match tokio::time::timeout(
        std::time::Duration::from_secs(3),
        state.oc_get_value("/api/session/active"),
    )
    .await
    {
        Ok(Ok(value)) => parse_active_sessions(&value),
        _ => None,
    }
}

/// Best-effort sync of direct user exchanges (sent from Desktop/TUI/another
/// client) in one coordinator session's upstream transcript into durable
/// board turns + chat messages. Board-chat-initiated turns are matched and
/// skipped so they are never duplicated or re-applied.
async fn sync_direct_coordinator_session(
    state: &AppState,
    project_id: &str,
    local_session_id: &str,
    upstream_session_id: &str,
) {
    let fetched = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state.oc_get_value(&format!("/api/session/{upstream_session_id}/message")),
    )
    .await;
    let value = match fetched {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => {
            tracing::debug!(
                session_id = %upstream_session_id,
                "direct coordinator sync transcript fetch failed: {err:?}"
            );
            return;
        }
        Err(_) => {
            tracing::warn!(
                session_id = %upstream_session_id,
                "direct coordinator sync transcript fetch timed out"
            );
            return;
        }
    };
    let exchanges = upstream_exchanges(&value);
    if exchanges.is_empty() {
        return;
    }
    let existing_turns =
        match load_sync_turns(state, project_id, local_session_id, upstream_session_id).await {
            Ok(turns) => turns,
            Err(err) => {
                tracing::warn!("direct coordinator sync turn lookup failed: {err}");
                return;
            }
        };
    let board_turns: Vec<&SyncTurnInfo> =
        existing_turns.iter().filter(|turn| !turn.direct).collect();
    let mut exchange_consumed = vec![false; exchanges.len()];
    let mut turn_matched = vec![false; board_turns.len()];

    // High-confidence matching: same upstream message id, the board prompt's
    // "User message: ..." echo of the stored body, or the same assistant
    // reply (stripped of any board-actions block).
    for (turn_index, turn) in board_turns.iter().enumerate() {
        for (exchange_index, exchange) in exchanges.iter().enumerate() {
            if exchange_consumed[exchange_index] {
                continue;
            }
            if exchange_matches_board_turn(exchange, turn) {
                exchange_consumed[exchange_index] = true;
                turn_matched[turn_index] = true;
                break;
            }
        }
    }
    // Fallback pairing for synthetic/legacy transcripts whose user item does
    // not echo the board prompt verbatim: pair an unmatched turn with the
    // earliest still-unmatched exchange whose user item is new relative to
    // that turn's pre-prompt baseline.
    for (turn_index, turn) in board_turns.iter().enumerate() {
        if turn_matched[turn_index] {
            continue;
        }
        for (exchange_index, exchange) in exchanges.iter().enumerate() {
            if exchange_consumed[exchange_index] {
                continue;
            }
            if item_is_new(exchange.user, &turn.baseline) {
                exchange_consumed[exchange_index] = true;
                turn_matched[turn_index] = true;
                break;
            }
        }
    }

    let existing_status: HashMap<&str, &str> = existing_turns
        .iter()
        .map(|turn| (turn.id.as_str(), turn.status.as_str()))
        .collect();
    let mut active_loaded = false;
    let mut active: Option<HashSet<String>> = None;
    for (exchange_index, exchange) in exchanges.iter().enumerate() {
        if exchange_consumed[exchange_index] {
            continue;
        }
        let user_text = exchange.user_text.trim();
        if user_text.is_empty() {
            continue;
        }
        let created = item_created(exchange.user);
        let turn_id = direct_sync_turn_id(
            upstream_session_id,
            exchange.user_id.as_deref(),
            created,
            &exchange.user_text,
        );
        if let Some(status) = existing_status.get(turn_id.as_str()) {
            if matches!(*status, "completed" | "finalizing" | "failed") {
                continue;
            }
        }
        let now = Utc::now().to_rfc3339();
        if !existing_status.contains_key(turn_id.as_str()) {
            let baseline_json = serde_json::to_string(&exchange.baseline.to_json())
                .unwrap_or_else(|_| "{}".to_owned());
            if let Err(err) = sqlx::query(
                "INSERT OR IGNORE INTO coordinator_turns \
                 (id, project_id, coordinator_session_id, upstream_session_id, \
                  user_message_id, upstream_message_id, baseline_json, status, \
                  reply_text, actions_json, error, attempts, unchanged_polls, \
                  last_snapshot, lease_until, created_at, updated_at, completed_at) \
                 VALUES (?, ?, ?, ?, NULL, ?, ?, 'pending', '', '[]', NULL, 0, 0, \
                         NULL, NULL, ?, ?, NULL)",
            )
            .bind(&turn_id)
            .bind(project_id)
            .bind(local_session_id)
            .bind(upstream_session_id)
            .bind(exchange.user_id.as_deref())
            .bind(&baseline_json)
            .bind(&now)
            .bind(&now)
            .execute(&state.pool)
            .await
            {
                tracing::warn!("direct coordinator sync turn insert failed: {err}");
                continue;
            }
        }
        let user_message_id = format!("{turn_id}-user");
        if let Err(err) = sqlx::query(
            "INSERT OR IGNORE INTO chat_messages \
             (id, project_id, coordinator_session_id, role, author_id, author_name, \
              body, actions_json, created_at) \
             VALUES (?, ?, ?, 'user', NULL, 'User', ?, '[]', ?)",
        )
        .bind(&user_message_id)
        .bind(project_id)
        .bind(local_session_id)
        .bind(&exchange.user_text)
        .bind(&now)
        .execute(&state.pool)
        .await
        {
            tracing::warn!("direct coordinator sync user message insert failed: {err}");
            continue;
        }
        if let Err(err) = sqlx::query(
            "UPDATE coordinator_turns SET \
               user_message_id = COALESCE(user_message_id, ?), \
               upstream_message_id = COALESCE(upstream_message_id, ?), \
               updated_at = ? WHERE id = ?",
        )
        .bind(&user_message_id)
        .bind(exchange.user_id.as_deref())
        .bind(&now)
        .bind(&turn_id)
        .execute(&state.pool)
        .await
        {
            tracing::warn!("direct coordinator sync turn link update failed: {err}");
        }
        let title_seed = truncate_session_label(user_text, 60);
        let _ = sqlx::query(
            "UPDATE coordinator_chat_sessions \
             SET title = CASE WHEN title IS NULL OR trim(title) = '' THEN ? ELSE title END, \
                 updated_at = ? \
             WHERE id = ?",
        )
        .bind(&title_seed)
        .bind(&now)
        .bind(local_session_id)
        .execute(&state.pool)
        .await;
        let raw_reply = exchange.joined_reply();
        if raw_reply.trim().is_empty() {
            continue;
        }
        if !active_loaded {
            active = fetch_active_set(state).await;
            active_loaded = true;
        }
        if !exchange_terminal(exchange, active.as_ref(), upstream_session_id) {
            continue;
        }
        let parts = exchange_parts(exchange);
        if let Err(err) = finalize_coordinator_turn(state, &turn_id, &raw_reply, true, &parts).await
        {
            tracing::warn!("direct coordinator sync finalize failed: {err:?}");
        }
    }
}

async fn sync_all_direct_coordinator_sessions(state: &AppState) {
    let rows = match sqlx::query(
        "SELECT id, project_id, session_id FROM coordinator_chat_sessions \
         WHERE session_id IS NOT NULL AND trim(session_id) <> '' \
         ORDER BY created_at ASC, rowid ASC",
    )
    .fetch_all(&state.pool)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!("direct coordinator sync session query failed: {err}");
            return;
        }
    };
    for row in &rows {
        let local_session_id: String = row.get("id");
        let project_id: String = row.get("project_id");
        let session_id: String = row.get("session_id");
        sync_direct_coordinator_session(state, &project_id, &local_session_id, &session_id).await;
    }
}

/// Grace period before an idle turn whose upstream session is gone is
/// marked failed (the upstream may still be starting up or between steps).
const COORDINATOR_TURN_STALE_GRACE_SECS: i64 = 60;

/// Complete timed-out/disconnected/orphaned turns in the background. Driven
/// by the coordinator tick so a late upstream turn is never orphaned: late
/// text, tool parts and board-actions are persisted and applied exactly
/// once. A turn whose upstream session is gone and which has made no
/// progress past the grace window fails visibly instead of staying pending
/// forever, and a crashed `finalizing` turn whose lease expired is
/// re-claimed. Errors are logged and skipped, never fatal.
async fn reconcile_coordinator_turns(state: &AppState) -> u64 {
    // First sync any direct exchanges (Desktop/TUI/another client) into
    // durable turns so their board-actions are applied exactly once by the
    // same finalize path as board-chat turns.
    sync_all_direct_coordinator_sessions(state).await;
    let now = Utc::now().to_rfc3339();
    let rows = match sqlx::query(&format!(
        "SELECT {COORDINATOR_TURN_COLUMNS} FROM coordinator_turns \
         WHERE status IN ('pending', 'partial') \
            OR (status = 'finalizing' AND (lease_until IS NULL OR lease_until < ?)) \
         ORDER BY created_at ASC, rowid ASC LIMIT 20"
    ))
    .bind(&now)
    .fetch_all(&state.pool)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!("coordinator turn reconcile query failed: {err}");
            return 0;
        }
    };
    let mut finalized = 0;
    for row in &rows {
        let turn = coordinator_turn_from_row(row);
        if reconcile_coordinator_turn(state, &turn).await {
            finalized += 1;
        }
    }
    finalized
}

/// Reconcile one durable turn: persist late/partial text and its
/// board-actions exactly once, or fail it visibly when its upstream session
/// is gone and it has not progressed past the grace window. Returns true
/// when this call completed the turn.
async fn reconcile_coordinator_turn(state: &AppState, turn: &CoordinatorTurn) -> bool {
    let fetched = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        state.oc_get_value(&format!(
            "/api/session/{}/message",
            turn.upstream_session_id
        )),
    )
    .await;
    let Ok(Ok(value)) = fetched else {
        tracing::warn!(
            turn_id = %turn.id,
            session_id = %turn.upstream_session_id,
            "coordinator turn reconcile fetch failed; will retry next tick"
        );
        if let Err(err) = sqlx::query(
            "UPDATE coordinator_turns SET attempts = attempts + 1, updated_at = ? WHERE id = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(&turn.id)
        .execute(&state.pool)
        .await
        {
            tracing::warn!("coordinator turn attempt bump failed: {err}");
        }
        return false;
    };
    let new_texts = assistant_texts_since(&value, &turn.baseline);
    let joined = new_texts.join("\n");
    if joined.trim().is_empty() {
        fail_stale_coordinator_turn(state, turn).await;
        return false;
    }
    let active = fetch_active_set(state).await;
    let terminal = coordinator_transcript_terminal(
        &value,
        &turn.baseline,
        active.as_ref(),
        &turn.upstream_session_id,
    );
    if terminal {
        let captured_parts = assistant_parts_since(&value, &turn.baseline);
        return match finalize_coordinator_turn(state, &turn.id, &joined, true, &captured_parts)
            .await
        {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(err) => {
                tracing::warn!("coordinator turn finalize failed: {err:?}");
                false
            }
        };
    }
    // Not terminal yet: persist visible progress for the next reload.
    let snapshot = chat_messages_snapshot(&value, &joined);
    let unchanged_polls =
        if turn.reply_text == joined && turn.last_snapshot.as_deref() == Some(snapshot.as_str()) {
            turn.unchanged_polls + 1
        } else {
            0
        };
    let now = Utc::now().to_rfc3339();
    if let Err(err) = sqlx::query(
        "UPDATE coordinator_turns SET reply_text = ?, unchanged_polls = ?, \
         last_snapshot = ?, attempts = attempts + 1, updated_at = ? WHERE id = ?",
    )
    .bind(&joined)
    .bind(unchanged_polls)
    .bind(&snapshot)
    .bind(&now)
    .bind(&turn.id)
    .execute(&state.pool)
    .await
    {
        tracing::warn!("coordinator turn progress update failed: {err}");
    }
    publish_json(
        state,
        json!({
            "type": "chat_partial",
            "project_id": turn.project_id,
            "session_id": turn.upstream_session_id,
            "coordinator_session_id": turn.coordinator_session_id,
            "text": joined,
            "parts": assistant_parts_since(&value, &turn.baseline),
            "messages": assistant_items_since(&value, &turn.baseline),
        }),
    );
    false
}

/// Fail a pending/partial turn visibly when it has captured no assistant
/// text, its upstream session is no longer active and it has not moved for
/// the grace window. A crashed `finalizing` turn (selected only once its
/// lease expired) is first released back to pending, so it is either
/// re-claimed by a later finalize or fails here instead of staying stuck.
async fn fail_stale_coordinator_turn(state: &AppState, turn: &CoordinatorTurn) {
    if turn.status == "finalizing" {
        // Exactly-once application stays guarded by the turn-action
        // primary key and the unique chat message per turn, so releasing
        // the crashed claim is safe. `updated_at` is deliberately kept so
        // the staleness window below still reflects the last progress.
        if let Err(err) = sqlx::query(
            "UPDATE coordinator_turns SET status = 'pending', lease_until = NULL \
             WHERE id = ? AND status = 'finalizing'",
        )
        .bind(&turn.id)
        .execute(&state.pool)
        .await
        {
            tracing::warn!("coordinator turn crashed-finalize release failed: {err}");
            return;
        }
    }
    let active = fetch_active_set(state).await;
    let Some(active) = active else {
        // State unknown: retry next tick.
        return;
    };
    if active.contains(&turn.upstream_session_id) {
        // Still running upstream: keep the turn pending.
        return;
    }
    let updated_at = chrono::DateTime::parse_from_rfc3339(&turn.updated_at)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    if (Utc::now() - updated_at).num_seconds() < COORDINATOR_TURN_STALE_GRACE_SECS {
        return;
    }
    let now = Utc::now().to_rfc3339();
    let marked = sqlx::query(
        "UPDATE coordinator_turns SET status = 'failed', error = ?, updated_at = ?, \
         lease_until = NULL WHERE id = ? AND status IN ('pending', 'partial')",
    )
    .bind("upstream turn ended without a reply")
    .bind(&now)
    .bind(&turn.id)
    .execute(&state.pool)
    .await;
    match marked {
        Ok(result) if result.rows_affected() == 1 => {
            publish_board_changed(state, &turn.project_id, None);
        }
        Ok(_) => {}
        Err(err) => tracing::warn!("coordinator turn stale-fail update failed: {err}"),
    }
}

/// Retry a failed/stale coordinator turn: reset it to pending and reconcile
/// it immediately with the same exactly-once guards. Human auth only (the
/// landing-choice pattern: API tokens are rejected even though they are not
/// on the route allowlist).
async fn retry_coordinator_turn(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath((project_id, turn_id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if user.is_api_token() {
        return Err(forbidden());
    }
    let row = sqlx::query(
        "SELECT id, status, lease_until FROM coordinator_turns WHERE id = ? AND project_id = ?",
    )
    .bind(&turn_id)
    .bind(&project_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let status: String = row.get("status");
    let lease_until: Option<String> = row.get("lease_until");
    let lease_active = lease_until
        .as_deref()
        .and_then(|lease| chrono::DateTime::parse_from_rfc3339(lease).ok())
        .is_some_and(|lease| lease.with_timezone(&Utc) > Utc::now());
    if status == "completed" || (status == "finalizing" && lease_active) {
        return Err(conflict("turn is already completed or being finalized"));
    }
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE coordinator_turns SET status = 'pending', error = NULL, lease_until = NULL, \
         attempts = attempts + 1, updated_at = ? WHERE id = ?",
    )
    .bind(&now)
    .bind(&turn_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    if let Some(turn) = fetch_coordinator_turn(&state, &turn_id).await? {
        let _ = reconcile_coordinator_turn(&state, &turn).await;
    }
    let row = sqlx::query(&format!(
        "SELECT {COORDINATOR_TURN_JSON_COLUMNS} FROM coordinator_turns WHERE id = ?"
    ))
    .bind(&turn_id)
    .fetch_one(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(Json(json!({ "turn": coordinator_turn_json(&row) })))
}

fn normalized_setting(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn coordinator_chat_model_body(provider_id: &str, model_id: &str, variant: Option<&str>) -> Value {
    let mut model = serde_json::Map::new();
    model.insert("id".to_owned(), json!(model_id));
    model.insert("providerID".to_owned(), json!(provider_id));
    if let Some(variant) = variant.map(str::trim).filter(|v| !v.is_empty()) {
        model.insert("variant".to_owned(), json!(variant));
    }
    json!({ "model": model })
}

/// A single local coordinator chat session: wraps at most one upstream
/// OpenCode session (`session_id`, null until its first message creates
/// one). Exactly one local session per project has `is_active`.
#[derive(Debug, Clone)]
struct CoordinatorSessionInfo {
    id: String,
    session_id: Option<String>,
    title: Option<String>,
    is_active: bool,
    created_at: String,
    updated_at: String,
    archived_at: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CoordinatorChatSessionQuery {
    coordinator_session_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CoordinatorSessionsQuery {
    include_archived: Option<String>,
    q: Option<String>,
}

impl CoordinatorSessionsQuery {
    fn includes_archived(&self) -> bool {
        self.include_archived
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| {
                matches!(
                    value.to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
    }
}

#[derive(Debug, Default, Deserialize)]
struct SessionInfoQuery {
    session_id: Option<String>,
}

fn truncate_session_label(text: &str, max_chars: usize) -> String {
    let single_line: String = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let trimmed = single_line.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{}…", head.trim_end())
    }
}

fn coordinator_session_label(
    title: Option<&str>,
    first_message: Option<&str>,
    is_active: bool,
    created_at: &str,
) -> String {
    if let Some(title) = title.map(str::trim).filter(|t| !t.is_empty()) {
        return truncate_session_label(title, 48);
    }
    if let Some(first) = first_message.map(str::trim).filter(|t| !t.is_empty()) {
        return truncate_session_label(first, 48);
    }
    if is_active {
        "New session".to_owned()
    } else {
        let day = created_at.get(..10).unwrap_or(created_at);
        format!("Session {day}")
    }
}

fn coordinator_session_info_from_row(row: &sqlx::sqlite::SqliteRow) -> CoordinatorSessionInfo {
    CoordinatorSessionInfo {
        id: row.get("id"),
        session_id: row
            .get::<Option<String>, _>("session_id")
            .filter(|s| !s.trim().is_empty()),
        title: row
            .get::<Option<String>, _>("title")
            .filter(|s| !s.trim().is_empty()),
        is_active: row.get::<i64, _>("is_active") != 0,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        archived_at: row
            .get::<Option<String>, _>("archived_at")
            .filter(|s| !s.trim().is_empty()),
    }
}

const COORDINATOR_SESSION_COLUMNS: &str =
    "id, session_id, title, is_active, created_at, updated_at, archived_at";

async fn fetch_coordinator_session(
    state: &AppState,
    project_id: &str,
    local_id: &str,
) -> Result<Option<CoordinatorSessionInfo>, (StatusCode, Json<Value>)> {
    let row = sqlx::query(&format!(
        "SELECT {COORDINATOR_SESSION_COLUMNS} FROM coordinator_chat_sessions \
         WHERE project_id = ? AND id = ?"
    ))
    .bind(project_id)
    .bind(local_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(row.as_ref().map(coordinator_session_info_from_row))
}

async fn active_coordinator_session(
    state: &AppState,
    project_id: &str,
) -> Result<Option<CoordinatorSessionInfo>, (StatusCode, Json<Value>)> {
    let row = sqlx::query(&format!(
        "SELECT {COORDINATOR_SESSION_COLUMNS} FROM coordinator_chat_sessions \
         WHERE project_id = ? AND is_active <> 0 AND archived_at IS NULL \
         ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1"
    ))
    .bind(project_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(row.as_ref().map(coordinator_session_info_from_row))
}

/// Keep the legacy per-project pointer (`coordinator_sessions.session_id`,
/// read by the settings/interrupt paths) synced to the active local
/// session's upstream id. Settings columns are untouched.
async fn sync_coordinator_active_pointer(
    state: &AppState,
    project_id: &str,
    upstream_session_id: Option<&str>,
) -> Result<(), (StatusCode, Json<Value>)> {
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO coordinator_sessions (project_id, session_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(project_id) DO UPDATE SET \
           session_id = excluded.session_id, updated_at = excluded.updated_at",
    )
    .bind(project_id)
    .bind(upstream_session_id)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(())
}

/// Claim pre-multi-session messages (coordinator_session_id IS NULL) for a
/// local session. Only called from the legacy-reconciliation path in
/// `ensure_active_coordinator_session`, i.e. while that session is the
/// project's current one.
async fn claim_orphan_chat_messages(
    state: &AppState,
    project_id: &str,
    local_id: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    sqlx::query(
        "UPDATE chat_messages SET coordinator_session_id = ? \
         WHERE project_id = ? AND coordinator_session_id IS NULL",
    )
    .bind(local_id)
    .bind(project_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(())
}

async fn insert_coordinator_session(
    state: &AppState,
    project_id: &str,
    upstream_session_id: Option<&str>,
) -> Result<CoordinatorSessionInfo, (StatusCode, Json<Value>)> {
    let now = Utc::now().to_rfc3339();
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO coordinator_chat_sessions \
         (id, project_id, session_id, title, is_active, created_at, updated_at) \
         VALUES (?, ?, ?, NULL, 1, ?, ?)",
    )
    .bind(&id)
    .bind(project_id)
    .bind(upstream_session_id)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    Ok(CoordinatorSessionInfo {
        id,
        session_id: upstream_session_id.map(str::to_owned),
        title: None,
        is_active: true,
        created_at: now.clone(),
        updated_at: now,
        archived_at: None,
    })
}

/// The project's active local coordinator session, creating/reconciling
/// one when necessary: a row flagged active wins; otherwise the legacy
/// `coordinator_sessions.session_id` pointer is wrapped (or matched to an
/// existing local row), otherwise the most recent local row is activated,
/// otherwise a fresh empty session is created.
async fn ensure_active_coordinator_session(
    state: &AppState,
    project_id: &str,
) -> Result<CoordinatorSessionInfo, (StatusCode, Json<Value>)> {
    if let Some(active) = active_coordinator_session(state, project_id).await? {
        return Ok(active);
    }
    let pointer_row =
        sqlx::query("SELECT session_id FROM coordinator_sessions WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal_error)?;
    let pointer = pointer_row.and_then(|row| {
        row.get::<Option<String>, _>("session_id")
            .filter(|s| !s.trim().is_empty())
    });
    if let Some(upstream) = pointer {
        let by_upstream = sqlx::query(&format!(
            "SELECT {COORDINATOR_SESSION_COLUMNS} FROM coordinator_chat_sessions \
             WHERE project_id = ? AND session_id = ? AND archived_at IS NULL \
             ORDER BY created_at DESC, rowid DESC LIMIT 1"
        ))
        .bind(project_id)
        .bind(&upstream)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?;
        if let Some(row) = &by_upstream {
            let info = coordinator_session_info_from_row(row);
            let activated = activate_coordinator_session(state, project_id, &info.id).await?;
            claim_orphan_chat_messages(state, project_id, &activated.id).await?;
            return Ok(activated);
        }
        let info = insert_coordinator_session(state, project_id, Some(&upstream)).await?;
        claim_orphan_chat_messages(state, project_id, &info.id).await?;
        return Ok(info);
    }
    let latest = sqlx::query(&format!(
        "SELECT {COORDINATOR_SESSION_COLUMNS} FROM coordinator_chat_sessions \
         WHERE project_id = ? AND archived_at IS NULL \
         ORDER BY created_at DESC, rowid DESC LIMIT 1"
    ))
    .bind(project_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    if let Some(row) = &latest {
        let info = coordinator_session_info_from_row(row);
        let activated = activate_coordinator_session(state, project_id, &info.id).await?;
        claim_orphan_chat_messages(state, project_id, &activated.id).await?;
        return Ok(activated);
    }
    let info = insert_coordinator_session(state, project_id, None).await?;
    claim_orphan_chat_messages(state, project_id, &info.id).await?;
    Ok(info)
}

/// Make `local_id` the project's active session (and sync the legacy
/// pointer). Caller must have verified the session belongs to the project.
async fn activate_coordinator_session(
    state: &AppState,
    project_id: &str,
    local_id: &str,
) -> Result<CoordinatorSessionInfo, (StatusCode, Json<Value>)> {
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE coordinator_chat_sessions SET is_active = 0 WHERE project_id = ?",
    )
    .bind(project_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    sqlx::query(
        "UPDATE coordinator_chat_sessions SET is_active = 1, updated_at = ? \
         WHERE project_id = ? AND id = ?",
    )
    .bind(&now)
    .bind(project_id)
    .bind(local_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    let info = fetch_coordinator_session(state, project_id, local_id)
        .await?
        .ok_or_else(not_found)?;
    sync_coordinator_active_pointer(state, project_id, info.session_id.as_deref()).await?;
    Ok(info)
}

/// Start a new empty local session and make it active, archiving (not
/// deleting) the previous one. A no-op returning the active session when
/// it is still empty, so repeated "New session" clicks cannot spam
/// empty sessions. Returns `(session, created)`.
async fn create_new_coordinator_session(
    state: &AppState,
    project_id: &str,
) -> Result<(CoordinatorSessionInfo, bool), (StatusCode, Json<Value>)> {
    let active = ensure_active_coordinator_session(state, project_id).await?;
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_messages WHERE coordinator_session_id = ?",
    )
    .bind(&active.id)
    .fetch_one(&state.pool)
    .await
    .map_err(internal_error)?;
    if count == 0 && active.session_id.is_none() {
        return Ok((active, false));
    }
    sqlx::query(
        "UPDATE coordinator_chat_sessions SET is_active = 0 WHERE project_id = ?",
    )
    .bind(project_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    let info = insert_coordinator_session(state, project_id, None).await?;
    sync_coordinator_active_pointer(state, project_id, None).await?;
    Ok((info, true))
}

async fn list_coordinator_sessions(
    state: &AppState,
    project_id: &str,
) -> Result<Vec<Value>, (StatusCode, Json<Value>)> {
    list_coordinator_sessions_filtered(state, project_id, false, None).await
}

async fn list_coordinator_sessions_filtered(
    state: &AppState,
    project_id: &str,
    include_archived: bool,
    search: Option<&str>,
) -> Result<Vec<Value>, (StatusCode, Json<Value>)> {
    let search = search
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let rows = sqlx::query(
        "SELECT ccs.id AS id, ccs.session_id AS session_id, ccs.title AS title, \
         ccs.is_active AS is_active, ccs.created_at AS created_at, \
         ccs.updated_at AS updated_at, ccs.archived_at AS archived_at, \
         (SELECT COUNT(*) FROM chat_messages cm \
           WHERE cm.coordinator_session_id = ccs.id) AS message_count, \
         (SELECT body FROM chat_messages cm \
           WHERE cm.coordinator_session_id = ccs.id \
           ORDER BY cm.created_at ASC, cm.rowid ASC LIMIT 1) AS first_message, \
         (SELECT body FROM chat_messages cm \
           WHERE cm.coordinator_session_id = ccs.id \
           ORDER BY cm.created_at DESC, cm.rowid DESC LIMIT 1) AS last_message \
         FROM coordinator_chat_sessions ccs WHERE ccs.project_id = ? \
         ORDER BY ccs.updated_at DESC, ccs.created_at DESC, ccs.rowid DESC",
    )
    .bind(project_id)
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let mut sessions = Vec::with_capacity(rows.len());
    for row in &rows {
        let info = coordinator_session_info_from_row(row);
        if !include_archived && info.archived_at.is_some() {
            continue;
        }
        let first_message: Option<String> = row.get("first_message");
        let last_message: Option<String> = row.get("last_message");
        let label = coordinator_session_label(
            info.title.as_deref(),
            first_message.as_deref(),
            info.is_active,
            &info.created_at,
        );
        let preview = last_message
            .as_deref()
            .map(|text| truncate_session_label(text, 80));
        if let Some(term) = &search {
            let matches = [
                info.title.as_deref(),
                Some(label.as_str()),
                preview.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|value| value.to_lowercase().contains(term));
            if !matches {
                continue;
            }
        }
        let archived = info.archived_at.is_some();
        sessions.push(json!({
            "id": info.id,
            "session_id": info.session_id,
            "title": info.title,
            "label": label,
            "is_active": info.is_active,
            "message_count": row.get::<i64, _>("message_count"),
            "preview": preview,
            "created_at": info.created_at,
            "updated_at": info.updated_at,
            "archived": archived,
            "archived_at": info.archived_at,
        }));
    }
    Ok(sessions)
}

async fn coordinator_session_value(
    state: &AppState,
    project_id: &str,
    local_id: &str,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let sessions = list_coordinator_sessions_filtered(state, project_id, true, None).await?;
    Ok(sessions
        .iter()
        .find(|s| s.get("id").and_then(Value::as_str) == Some(local_id))
        .cloned()
        .unwrap_or_else(|| json!({ "id": local_id })))
}

fn upstream_session_value(info: &CoordinatorSessionInfo) -> Value {
    info.session_id
        .clone()
        .map(Value::String)
        .unwrap_or(Value::Null)
}

async fn get_coordinator_chat_sessions(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Query(query): Query<CoordinatorSessionsQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let active = ensure_active_coordinator_session(&state, &project_id).await?;
    let sessions = list_coordinator_sessions_filtered(
        &state,
        &project_id,
        query.includes_archived(),
        query.q.as_deref(),
    )
    .await?;
    Ok(Json(json!({
        "sessions": sessions,
        "active_coordinator_session_id": active.id,
        "coordinator_session_id": active.id,
        "session_id": upstream_session_value(&active),
    })))
}

async fn post_new_coordinator_chat_session(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let (info, created) = create_new_coordinator_session(&state, &project_id).await?;
    publish_json(
        &state,
        json!({
            "type": "chat_message",
            "project_id": project_id,
            "session_id": upstream_session_value(&info),
            "coordinator_session_id": info.id,
        }),
    );
    publish_board_changed(&state, &project_id, None);
    let session = coordinator_session_value(&state, &project_id, &info.id).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Json(json!({
            "status": "new_session",
            "created": created,
            "coordinator_session_id": info.id,
            "session_id": upstream_session_value(&info),
            "session": session,
        })),
    ))
}

async fn post_activate_coordinator_chat_session(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath((project_id, local_id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let Some(target) = fetch_coordinator_session(&state, &project_id, &local_id).await? else {
        return Err(not_found());
    };
    if target.archived_at.is_some() {
        return Err(conflict("archived session cannot be activated"));
    }
    let info = activate_coordinator_session(&state, &project_id, &local_id).await?;
    publish_json(
        &state,
        json!({
            "type": "chat_message",
            "project_id": project_id,
            "session_id": upstream_session_value(&info),
            "coordinator_session_id": info.id,
        }),
    );
    publish_board_changed(&state, &project_id, None);
    let session = coordinator_session_value(&state, &project_id, &info.id).await?;
    Ok(Json(json!({
        "status": "activated",
        "coordinator_session_id": info.id,
        "session_id": upstream_session_value(&info),
        "session": session,
    })))
}

async fn patch_coordinator_chat_session(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath((project_id, local_id)): AxumPath<(String, String)>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let Some(session) = fetch_coordinator_session(&state, &project_id, &local_id).await? else {
        return Err(not_found());
    };
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if title.is_empty() {
        return Err(bad_request("session title cannot be empty"));
    }
    if title.chars().count() > 200 {
        return Err(bad_request("session title is too long"));
    }
    let mut upstream_synced = false;
    let mut upstream_note: Option<String> = None;
    if let Some(upstream_id) = session.session_id.as_deref() {
        match state
            .oc_patch(
                &format!("/session/{}", encode_path_segment(upstream_id)),
                &json!({ "title": title }),
            )
            .await
        {
            Ok(_) => upstream_synced = true,
            Err(err) if upstream_endpoint_missing(&err) => {
                upstream_note = Some(
                    "upstream does not support session rename; local title updated, \
                     upstream title not synced"
                        .to_owned(),
                );
            }
            Err(err) => return Err(bad_gateway(err)),
        }
    } else {
        upstream_note =
            Some("no upstream session; local title updated, upstream title not synced".to_owned());
    }
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE coordinator_chat_sessions SET title = ?, updated_at = ? \
         WHERE project_id = ? AND id = ?",
    )
    .bind(title)
    .bind(&now)
    .bind(&project_id)
    .bind(&local_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    let session_value = coordinator_session_value(&state, &project_id, &local_id).await?;
    let session_upstream_id = session_value
        .get("session_id")
        .cloned()
        .unwrap_or(Value::Null);
    publish_board_changed(&state, &project_id, None);
    Ok(Json(json!({
        "status": "renamed",
        "coordinator_session_id": local_id,
        "session_id": session_upstream_id,
        "title": title,
        "upstream_synced": upstream_synced,
        "upstream_note": upstream_note,
        "session": session_value,
    })))
}

async fn delete_coordinator_chat_session(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath((project_id, local_id)): AxumPath<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let Some(session) = fetch_coordinator_session(&state, &project_id, &local_id).await? else {
        return Err(not_found());
    };
    let now_dt = Utc::now();
    let now = now_dt.to_rfc3339();
    let archived_ms = now_dt.timestamp_millis();
    let mut upstream_synced = false;
    let mut upstream_note: Option<String> = None;
    if let Some(upstream_id) = session.session_id.as_deref() {
        match state
            .oc_patch(
                &format!("/session/{}", encode_path_segment(upstream_id)),
                &json!({ "time": { "archived": archived_ms } }),
            )
            .await
        {
            Ok(_) => upstream_synced = true,
            Err(err) if upstream_endpoint_missing(&err) => {
                upstream_note = Some(
                    "upstream does not support session archiving; archived locally, \
                     upstream not synced"
                        .to_owned(),
                );
            }
            Err(err) => {
                upstream_note = Some(format!(
                    "upstream archive failed to sync ({err}); archived locally, upstream not synced"
                ));
            }
        }
    } else {
        upstream_note =
            Some("no upstream session; archived locally, upstream not synced".to_owned());
    }
    let was_active = session.is_active;
    sqlx::query(
        "UPDATE coordinator_chat_sessions SET archived_at = ?, updated_at = ?, is_active = 0 \
         WHERE project_id = ? AND id = ?",
    )
    .bind(&now)
    .bind(&now)
    .bind(&project_id)
    .bind(&local_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    let active_id = if was_active {
        let latest = sqlx::query(&format!(
            "SELECT {COORDINATOR_SESSION_COLUMNS} FROM coordinator_chat_sessions \
             WHERE project_id = ? AND archived_at IS NULL \
             ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1"
        ))
        .bind(&project_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?;
        if let Some(row) = &latest {
            let info = coordinator_session_info_from_row(row);
            activate_coordinator_session(&state, &project_id, &info.id)
                .await?
                .id
        } else {
            let info = insert_coordinator_session(&state, &project_id, None).await?;
            sync_coordinator_active_pointer(&state, &project_id, None).await?;
            info.id
        }
    } else {
        active_coordinator_session(&state, &project_id)
            .await?
            .map(|info| info.id)
            .unwrap_or_default()
    };
    publish_json(
        &state,
        json!({
            "type": "chat_message",
            "project_id": project_id,
            "session_id": Value::Null,
            "coordinator_session_id": active_id,
        }),
    );
    publish_board_changed(&state, &project_id, None);
    let session_value = coordinator_session_value(&state, &project_id, &local_id).await?;
    Ok(Json(json!({
        "status": "archived",
        "coordinator_session_id": local_id,
        "archived": true,
        "upstream_synced": upstream_synced,
        "upstream_note": upstream_note,
        "active_coordinator_session_id": active_id,
        "session": session_value,
    })))
}

fn parse_message_action_id(payload: &Value) -> Result<String, (StatusCode, Json<Value>)> {
    for key in ["message_id", "messageID", "messageId"] {
        if let Some(value) = payload.get(key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
    }
    Err(bad_request("message_id is required"))
}

fn upstream_unsupported(message: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({ "error": message, "message": message })),
    )
}

/// V2 revert is stage-then-commit: stage the target message, then commit.
/// A 404/405 from either call means the upstream lacks the capability; that
/// is surfaced as 501 and the commit is never called after a rejected stage.
async fn upstream_revert_session_to_message(
    state: &AppState,
    upstream_session_id: &str,
    message_id: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    let session_path = format!("/api/session/{}", encode_path_segment(upstream_session_id));
    state
        .oc_post(
            &format!("{session_path}/revert/stage"),
            &json!({ "messageID": message_id }),
        )
        .await
        .map_err(|err| {
            if upstream_endpoint_missing(&err) {
                upstream_unsupported(
                    "upstream OpenCode does not support reverting a session from a message",
                )
            } else {
                bad_gateway(err)
            }
        })?;
    state
        .oc_post(&format!("{session_path}/revert/commit"), &json!({}))
        .await
        .map_err(|err| {
            if upstream_endpoint_missing(&err) {
                upstream_unsupported(
                    "upstream OpenCode does not support committing a session revert",
                )
            } else {
                bad_gateway(err)
            }
        })?;
    Ok(())
}

fn upstream_value_text(value: &Value, key: &str) -> Option<String> {
    for obj in [Some(value), value.get("data")].into_iter().flatten() {
        if let Some(text) = obj.get(key).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Legacy fork endpoint: `POST /session/{id}/fork` with `{"messageID": ...}`.
/// Tolerates a bare Session object or a `{data: {...}}` wrapper.
async fn upstream_fork_session_from_message(
    state: &AppState,
    upstream_session_id: &str,
    message_id: &str,
) -> Result<(String, Option<String>), (StatusCode, Json<Value>)> {
    let value = state
        .oc_post(
            &format!("/session/{}/fork", encode_path_segment(upstream_session_id)),
            &json!({ "messageID": message_id }),
        )
        .await
        .map_err(|err| {
            if upstream_endpoint_missing(&err) {
                upstream_unsupported(
                    "upstream OpenCode does not support forking a session from a message",
                )
            } else {
                bad_gateway(err)
            }
        })?;
    let Some(session_id) = upstream_value_text(&value, "id") else {
        return Err(bad_gateway(
            "upstream fork response did not include a session id".to_owned(),
        ));
    };
    let title = upstream_value_text(&value, "title");
    Ok((session_id, title))
}

fn truncate_fork_session_title(title: String) -> String {
    if title.chars().count() > 200 {
        title.chars().take(200).collect()
    } else {
        title
    }
}

async fn post_coordinator_chat_session_revert(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath((project_id, local_id)): AxumPath<(String, String)>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let Some(session) = fetch_coordinator_session(&state, &project_id, &local_id).await? else {
        return Err(not_found());
    };
    let Some(upstream_id) = session.session_id else {
        return Err(bad_request("coordinator session has no upstream session"));
    };
    let message_id = parse_message_action_id(&payload)?;
    upstream_revert_session_to_message(&state, &upstream_id, &message_id).await?;
    publish_json(
        &state,
        json!({
            "type": "chat_message",
            "project_id": project_id,
            "session_id": upstream_id,
            "coordinator_session_id": local_id,
        }),
    );
    publish_board_changed(&state, &project_id, None);
    Ok(Json(json!({
        "status": "reverted",
        "coordinator_session_id": local_id,
        "session_id": upstream_id,
        "message_id": message_id,
    })))
}

async fn post_coordinator_chat_session_fork(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath((project_id, local_id)): AxumPath<(String, String)>,
    Json(payload): Json<Value>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let Some(session) = fetch_coordinator_session(&state, &project_id, &local_id).await? else {
        return Err(not_found());
    };
    let Some(upstream_id) = session.session_id.clone() else {
        return Err(bad_request("coordinator session has no upstream session"));
    };
    let message_id = parse_message_action_id(&payload)?;
    let (new_upstream_id, upstream_title) =
        upstream_fork_session_from_message(&state, &upstream_id, &message_id).await?;
    let title = upstream_title
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| {
            let source = session
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("session");
            format!("Fork of {source}")
        });
    let title = truncate_fork_session_title(title);
    let inserted = insert_coordinator_session(&state, &project_id, Some(&new_upstream_id)).await?;
    sqlx::query("UPDATE coordinator_chat_sessions SET title = ? WHERE project_id = ? AND id = ?")
        .bind(&title)
        .bind(&project_id)
        .bind(&inserted.id)
        .execute(&state.pool)
        .await
        .map_err(internal_error)?;
    let info = activate_coordinator_session(&state, &project_id, &inserted.id).await?;
    let new_local_id = info.id;
    publish_json(
        &state,
        json!({
            "type": "chat_message",
            "project_id": project_id,
            "session_id": new_upstream_id,
            "coordinator_session_id": new_local_id,
        }),
    );
    publish_board_changed(&state, &project_id, None);
    let session_value = coordinator_session_value(&state, &project_id, &new_local_id).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "status": "forked",
            "coordinator_session_id": new_local_id,
            "session_id": new_upstream_id,
            "created": true,
            "session": session_value,
        })),
    ))
}

async fn get_coordinator_chat_messages(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Query(query): Query<CoordinatorChatSessionQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let active = ensure_active_coordinator_session(&state, &project_id).await?;
    let target = match query
        .coordinator_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(local_id) => fetch_coordinator_session(&state, &project_id, local_id)
            .await?
            .ok_or_else(not_found)?,
        None => active.clone(),
    };
    if let Some(upstream_session_id) = target.session_id.as_deref() {
        sync_direct_coordinator_session(&state, &project_id, &target.id, upstream_session_id).await;
    }
    let rows = sqlx::query(
        "SELECT id, role, author_name, body, actions_json, parts_json, created_at, turn_id \
         FROM chat_messages WHERE project_id = ? AND coordinator_session_id = ? \
         ORDER BY created_at ASC, rowid ASC",
    )
    .bind(&project_id)
    .bind(&target.id)
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let messages: Vec<Value> = rows
        .iter()
        .map(|row| {
            let actions_text: String = row.get("actions_json");
            let actions: Value = serde_json::from_str::<Value>(&actions_text)
                .ok()
                .filter(|v: &Value| v.is_array())
                .unwrap_or_else(|| json!([]));
            let parts_text: Option<String> = row
                .try_get::<Option<String>, _>("parts_json")
                .ok()
                .flatten();
            let parts: Value = parts_text
                .as_deref()
                .and_then(|t| serde_json::from_str::<Value>(t).ok())
                .filter(|v: &Value| v.is_array())
                .unwrap_or_else(|| json!([]));
            json!({
                "id": row.get::<String, _>("id"),
                "role": row.get::<String, _>("role"),
                "author_name": row.get::<String, _>("author_name"),
                "body": row.get::<String, _>("body"),
                "actions": actions,
                "parts": parts,
                "created_at": row.get::<String, _>("created_at"),
                "turn_id": row.get::<Option<String>, _>("turn_id"),
                "coordinator_session_id": target.id,
            })
        })
        .collect();
    // Non-completed durable turns: a reload (or a restart mid-turn) shows
    // the pending/partial/failed turn progressing instead of a hanging
    // user message with no reply state.
    let turn_rows = sqlx::query(&format!(
        "SELECT {COORDINATOR_TURN_JSON_COLUMNS}, upstream_message_id, \
         (SELECT body FROM chat_messages cm WHERE cm.id = coordinator_turns.user_message_id) \
             AS user_message_body \
         FROM coordinator_turns \
         WHERE project_id = ? AND coordinator_session_id = ? AND status != 'completed' \
         ORDER BY created_at ASC, rowid ASC"
    ))
    .bind(&project_id)
    .bind(&target.id)
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let turns: Vec<Value> = turn_rows
        .iter()
        .map(|row| {
            let mut turn = coordinator_turn_json(row);
            turn["user_message_body"] = json!(row.get::<Option<String>, _>("user_message_body"));
            turn["upstream_message_id"] =
                json!(row.get::<Option<String>, _>("upstream_message_id"));
            turn
        })
        .collect();
    let sessions = list_coordinator_sessions(&state, &project_id).await?;
    Ok(Json(json!({
        "session_id": upstream_session_value(&target),
        "coordinator_session_id": target.id,
        "active_coordinator_session_id": active.id,
        "sessions": sessions,
        "messages": messages,
        "turns": turns,
    })))
}

async fn get_coordinator_chat_transcript(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Query(query): Query<CoordinatorChatSessionQuery>,
    Query(pagination): Query<TranscriptPaginationQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let page = pagination.validated()?;
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let target = match query
        .coordinator_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(local_id) => fetch_coordinator_session(&state, &project_id, local_id)
            .await?
            .ok_or_else(not_found)?,
        None => ensure_active_coordinator_session(&state, &project_id).await?,
    };
    if let Some(upstream_session_id) = target.session_id.as_deref() {
        sync_direct_coordinator_session(&state, &project_id, &target.id, upstream_session_id).await;
    }
    let Some(session_id) = target.session_id else {
        return Err(bad_request(
            "no session for this project's coordinator chat",
        ));
    };
    let path = with_query(
        format!("/api/session/{session_id}/message"),
        &page.query_string(),
    );
    let value = state.oc_get(&path).await?;
    Ok(Json(value))
}

/// Resolve the coordinator session a chat request targets: the named local
/// session (activated nowhere here) or the project's active one.
async fn coordinator_chat_target(
    state: &AppState,
    project_id: &str,
    coordinator_session_id: Option<&str>,
) -> Result<CoordinatorSessionInfo, (StatusCode, Json<Value>)> {
    match coordinator_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(local_id) => fetch_coordinator_session(state, project_id, local_id)
            .await?
            .ok_or_else(not_found),
        None => ensure_active_coordinator_session(state, project_id).await,
    }
}

/// Raw inbox entries from an upstream inbox listing. OpenCode envelopes its
/// payload as `{data: [...]}` (or `{data:{items:[...]}}`) and older builds
/// have no inbox at all, so every plausible location is checked.
fn upstream_inbox_items(value: &Value) -> Vec<Value> {
    let data = value.get("data");
    let candidates = [
        Some(value),
        data,
        value.get("items"),
        value.get("inbox"),
        data.and_then(|data| data.get("items")),
        data.and_then(|data| data.get("inbox")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(items) = candidate.as_array() {
            return items.clone();
        }
    }
    Vec::new()
}

/// Normalize one upstream inbox entry into the additive board shape
/// `{id, message, status, raw}`. Shapes vary across OpenCode versions, so
/// the same tolerant lookup used for events applies.
fn normalize_inbox_item(item: &Value) -> Value {
    if !item.is_object() {
        return json!({
            "id": "",
            "message": item.as_str().unwrap_or_default(),
            "status": "",
            "raw": item,
        });
    }
    let id = lookup_event_string(
        item,
        &[
            "id",
            "itemID",
            "itemId",
            "item_id",
            "messageID",
            "messageId",
            "message_id",
            "inboxID",
            "inboxId",
            "inbox_id",
        ],
    )
    .unwrap_or_default();
    let status = lookup_event_string(item, &["status", "state", "kind"]).unwrap_or_default();
    let message = lookup_event_string(item, &["message", "text", "prompt", "body", "content"])
        .or_else(|| {
            item.get("message")
                .and_then(|message| lookup_event_string(message, &["text", "body", "content"]))
        })
        .or_else(|| {
            item.get("parts").and_then(Value::as_array).map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<String>()
            })
        })
        .unwrap_or_default();
    json!({ "id": id, "message": message, "status": status, "raw": item })
}

/// An upstream that predates the inbox answers 404/405; that is a missing
/// capability, not a board failure.
fn upstream_endpoint_missing(err: &str) -> bool {
    err.contains("opencode 404") || err.contains("opencode 405")
}

/// Percent-encode one path segment (RFC 3986 unreserved bytes pass through)
/// so an opaque inbox item id can never inject extra path segments into the
/// proxied upstream URL.
fn encode_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn normalize_session_timestamp(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        Some(Value::Number(number)) => {
            let raw = number
                .as_i64()
                .or_else(|| number.as_f64().map(|f| f as i64))?;
            let dt = if raw.abs() >= 10_000_000_000 {
                DateTime::<Utc>::from_timestamp_millis(raw)
            } else {
                DateTime::<Utc>::from_timestamp(raw, 0)
            }?;
            Some(dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        }
        _ => None,
    }
}

fn session_string_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

/// Normalize an upstream V2 session payload (`{"data": {...}}` or a raw
/// session object) into the additive board session-info shape. Never
/// fabricates data: missing upstream fields stay null.
fn normalize_session_info(session_id: &str, value: &Value) -> Value {
    let session = value
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(value);
    let id = session_string_field(session, &["id", "sessionID", "session_id"])
        .unwrap_or_else(|| session_id.to_owned());
    let model_raw = session.get("model");
    let model_obj = model_raw.filter(|model| model.is_object());
    // A model field can live on the nested `model` object or flat on the
    // session; the nested form wins when both are present.
    let model_field = |keys: &[&str]| {
        model_obj
            .and_then(|model| session_string_field(model, keys))
            .or_else(|| session_string_field(session, keys))
    };
    let provider_id = model_field(&["providerID", "provider_id", "provider"]);
    let model_id = model_field(&["id", "modelID", "model_id"]).or_else(|| {
        model_raw
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });
    let variant = model_field(&["variant"]);
    let model = if let Some(model) = model_obj {
        model.clone()
    } else if model_id.is_some() {
        let mut map = serde_json::Map::new();
        if let Some(id) = &model_id {
            map.insert("id".to_owned(), json!(id));
        }
        if let Some(provider) = &provider_id {
            map.insert("providerID".to_owned(), json!(provider));
        }
        if let Some(variant) = &variant {
            map.insert("variant".to_owned(), json!(variant));
        }
        Value::Object(map)
    } else {
        Value::Null
    };
    let agent = match session.get("agent") {
        Some(agent @ Value::String(_)) => agent.clone(),
        Some(agent) if agent.is_object() => session_string_field(agent, &["slug", "id", "name"])
            .map(Value::String)
            .unwrap_or_else(|| agent.clone()),
        _ => Value::Null,
    };
    let time = session.get("time").filter(|time| time.is_object());
    let time_field = |key: &str| time.and_then(|time| time.get(key));
    let created_at = normalize_session_timestamp(time_field("created"))
        .or_else(|| normalize_session_timestamp(session.get("created_at")));
    let updated_at = normalize_session_timestamp(time_field("updated"))
        .or_else(|| normalize_session_timestamp(session.get("updated_at")));
    let archived_at = normalize_session_timestamp(time_field("archived"))
        .or_else(|| normalize_session_timestamp(session.get("archived_at")));
    let archived = archived_at.is_some()
        || session
            .get("archived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    json!({
        "id": id,
        "title": session.get("title").cloned().unwrap_or(Value::Null),
        "agent": agent,
        "model": model,
        "provider_id": provider_id,
        "model_id": model_id,
        "variant": variant,
        "cost": session.get("cost").cloned().unwrap_or(Value::Null),
        "tokens": session.get("tokens").cloned().unwrap_or(Value::Null),
        "time": time.cloned().unwrap_or(Value::Null),
        "created_at": created_at,
        "updated_at": updated_at,
        "archived_at": archived_at,
        "archived": archived,
        "raw": session,
    })
}

async fn fetch_upstream_session_info(
    state: &AppState,
    session_id: &str,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let path = format!("/api/session/{}", encode_path_segment(session_id));
    match state.oc_get_value(&path).await {
        Ok(value) => Ok(normalize_session_info(session_id, &value)),
        Err(err) if upstream_endpoint_missing(&err) => Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "error": "upstream does not support session info",
                "message": "session info is unsupported by this upstream OpenCode version",
            })),
        )),
        Err(err) => Err(bad_gateway(err)),
    }
}

async fn get_session_info(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(session_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Err(bad_request("session id is required"));
    }
    fetch_upstream_session_info(&state, session_id)
        .await
        .map(Json)
}

async fn get_card_session_info(
    State(state): State<AppState>,
    user: AuthUser,
    AxumPath(card_id): AxumPath<String>,
    Query(query): Query<SessionInfoQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let row = sqlx::query("SELECT session_id, project_id FROM cards WHERE id = ?")
        .bind(&card_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let project_id: String = row.get("project_id");
    user.require_project_scope(&project_id)?;
    let card_session_id: Option<String> = row.get("session_id");
    let session_id = query
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            card_session_id
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty())
        });
    let Some(session_id) = session_id else {
        return Err(bad_request("card has no session"));
    };
    fetch_upstream_session_info(&state, &session_id)
        .await
        .map(Json)
}

async fn get_coordinator_chat_inbox(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Query(query): Query<CoordinatorChatSessionQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let target = coordinator_chat_target(
        &state,
        &project_id,
        query.coordinator_session_id.as_deref(),
    )
    .await?;
    let Some(session_id) = target.session_id else {
        return Ok(Json(json!({ "session_id": Value::Null, "items": [] })));
    };
    match state
        .oc_get_value(&format!("/api/session/{session_id}/inbox"))
        .await
    {
        Ok(value) => Ok(Json(json!({
            "session_id": session_id,
            "items": upstream_inbox_items(&value).iter().map(normalize_inbox_item).collect::<Vec<_>>(),
        }))),
        Err(err) if upstream_endpoint_missing(&err) => Ok(Json(json!({
            "session_id": session_id,
            "items": [],
        }))),
        Err(err) => Err(bad_gateway(err)),
    }
}

async fn post_coordinator_chat_inbox_cancel(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath((project_id, item_id)): AxumPath<(String, String)>,
    Query(query): Query<CoordinatorChatSessionQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let target = coordinator_chat_target(
        &state,
        &project_id,
        query.coordinator_session_id.as_deref(),
    )
    .await?;
    let Some(session_id) = target.session_id else {
        return Err(bad_request(
            "no session for this project's coordinator chat",
        ));
    };
    match state
        .oc_delete_value(&format!(
            "/api/session/{session_id}/inbox/{}",
            encode_path_segment(&item_id)
        ))
        .await
    {
        Ok(upstream) => Ok(Json(json!({
            "cancelled": true,
            "item_id": item_id,
            "upstream": upstream,
        }))),
        Err(err) if upstream_endpoint_missing(&err) => Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "error": "upstream does not support inbox cancellation" })),
        )),
        Err(err) => Err(bad_gateway(err)),
    }
}

/// "Clear chat" now starts a NEW coordinator session instead of deleting
/// history: the previous session and its messages are archived (and can
/// be switched back to via the sessions endpoints), the new empty session
/// becomes active, project settings are preserved, and no upstream
/// OpenCode session is deleted. `messages_deleted` stays in the response
/// (always 0) for backwards compatibility with existing clients.
async fn clear_coordinator_chat(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let previous = ensure_active_coordinator_session(&state, &project_id).await?;
    let (info, _created) = create_new_coordinator_session(&state, &project_id).await?;
    publish_json(
        &state,
        json!({
            "type": "chat_message",
            "project_id": project_id,
            "session_id": upstream_session_value(&info),
            "coordinator_session_id": info.id,
        }),
    );
    publish_board_changed(&state, &project_id, None);
    let session = coordinator_session_value(&state, &project_id, &info.id).await?;
    Ok(Json(json!({
        "status": "new_session",
        "messages_deleted": 0,
        "coordinator_session_id": info.id,
        "session_id": upstream_session_value(&info),
        "previous_coordinator_session_id": previous.id,
        "previous_session_id": upstream_session_value(&previous),
        "session": session,
    })))
}

async fn interrupt_coordinator_chat(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let active = ensure_active_coordinator_session(&state, &project_id).await?;
    let Some(session_id) = active.session_id else {
        return Err(bad_request("no session for coordinator chat"));
    };
    state
        .oc_post(
            &format!("/api/session/{session_id}/interrupt"),
            &json!({}),
        )
        .await
        .map_err(bad_gateway)?;
    Ok(Json(json!({ "status": "interrupted" })))
}

async fn get_coordinator_chat_settings(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let row = sqlx::query(
        "SELECT provider_id, model_id, variant, session_id, agent_slug \
         FROM coordinator_sessions WHERE project_id = ?",
    )
    .bind(&project_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let (provider_id, model_id, variant, session_id, agent_slug) = match row {
        Some(row) => (
            row.get::<Option<String>, _>("provider_id"),
            row.get::<Option<String>, _>("model_id"),
            row.get::<Option<String>, _>("variant"),
            row.get::<Option<String>, _>("session_id")
                .filter(|s| !s.trim().is_empty()),
            row.get::<Option<String>, _>("agent_slug")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
        ),
        None => (None, None, None, None, None),
    };
    let active_local_id = active_coordinator_session(&state, &project_id)
        .await?
        .map(|info| info.id);
    Ok(Json(json!({
        "provider_id": provider_id,
        "model_id": model_id,
        "variant": variant,
        "session_id": session_id,
        "agent_slug": agent_slug,
        "coordinator_session_id": active_local_id,
    })))
}

async fn put_coordinator_chat_settings(
    State(state): State<AppState>,
    _user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.project_exists(&project_id).await? {
        return Err(not_found());
    }
    let provider_id = normalized_setting(&payload, "provider_id");
    let model_id = normalized_setting(&payload, "model_id");
    let variant = normalized_setting(&payload, "variant");
    if provider_id.is_some() != model_id.is_some() {
        return Err(bad_request(
            "provider_id and model_id must be set together",
        ));
    }
    let existing_row = sqlx::query(
        "SELECT session_id, provider_id, model_id, variant, agent_slug \
         FROM coordinator_sessions WHERE project_id = ?",
    )
    .bind(&project_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let (existing_session_id, existing_provider_id, existing_model_id, existing_variant, existing_agent_slug) =
        match existing_row {
            Some(row) => (
                row.get::<Option<String>, _>("session_id")
                    .filter(|s| !s.trim().is_empty()),
                row.get::<Option<String>, _>("provider_id"),
                row.get::<Option<String>, _>("model_id"),
                row.get::<Option<String>, _>("variant"),
                row.get::<Option<String>, _>("agent_slug")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
            ),
            None => (None, None, None, None, None),
        };
    // Settings fields are independent: a payload that omits the
    // provider/model keys (e.g. an agent_slug-only update) preserves the
    // stored model triple, and a payload that omits `agent_slug`
    // preserves the stored slug. Explicit nulls/empties (key present)
    // clear the corresponding field, as before.
    let model_keys_present = payload.get("provider_id").is_some()
        || payload.get("model_id").is_some()
        || payload.get("variant").is_some();
    let (effective_provider_id, effective_model_id, effective_variant) = if model_keys_present {
        (provider_id.clone(), model_id.clone(), variant.clone())
    } else {
        (
            existing_provider_id,
            existing_model_id,
            existing_variant,
        )
    };
    let agent_slug = if payload.get("agent_slug").is_some() {
        normalized_setting(&payload, "agent_slug")
    } else {
        existing_agent_slug
    };
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO coordinator_sessions \
         (project_id, session_id, provider_id, model_id, variant, agent_slug, created_at, updated_at) \
         VALUES (?, NULL, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(project_id) DO UPDATE SET \
           provider_id = excluded.provider_id, \
           model_id = excluded.model_id, \
           variant = excluded.variant, \
           agent_slug = excluded.agent_slug, \
           updated_at = excluded.updated_at",
    )
    .bind(&project_id)
    .bind(&effective_provider_id)
    .bind(&effective_model_id)
    .bind(&effective_variant)
    .bind(&agent_slug)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    if let (Some(session_id), Some(provider), Some(model)) =
        (&existing_session_id, &provider_id, &model_id)
    {
        state
            .oc_post(
                &format!("/api/session/{session_id}/model"),
                &coordinator_chat_model_body(provider, model, variant.as_deref()),
            )
            .await
            .map_err(bad_gateway)?;
    }
    let active_local_id = active_coordinator_session(&state, &project_id)
        .await?
        .map(|info| info.id);
    Ok(Json(json!({
        "provider_id": effective_provider_id,
        "model_id": effective_model_id,
        "variant": effective_variant,
        "session_id": existing_session_id,
        "agent_slug": agent_slug,
        "coordinator_session_id": active_local_id,
    })))
}

/// Validate optional prompt attachments (`files[].{name,mime,data_base64}`)
/// and convert them to the upstream prompt file shape
/// (`{data, mime, name, source:{type:"inline"}}`). Every file is validated
/// before any upstream call so an invalid attachment rejects the whole
/// request with no prompt sent. `data_base64` must be a non-empty
/// base64-charset string (`=` only as trailing padding) whose decoded size
/// (estimated as len*3/4) is at most 2MB. Shared by coordinator chat and
/// card-session prompts (chat parity 5/6).
fn validated_prompt_files(
    payload: &Value,
) -> Result<Vec<Value>, (StatusCode, Json<Value>)> {
    let mut chat_files: Vec<Value> = Vec::new();
    if let Some(files_value) = payload.get("files") {
        if !files_value.is_null() {
            let files_array = files_value
                .as_array()
                .ok_or_else(|| bad_request("files must be an array"))?;
            for file in files_array {
                let data_base64 = file
                    .get("data_base64")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if data_base64.is_empty() {
                    return Err(bad_request("files[].data_base64 is required"));
                }
                let mut seen_padding = false;
                for ch in data_base64.chars() {
                    match ch {
                        'A'..='Z' | 'a'..='z' | '0'..='9' | '+' | '/' => {
                            if seen_padding {
                                return Err(bad_request(
                                    "files[].data_base64 is not valid base64",
                                ));
                            }
                        }
                        '=' => {
                            seen_padding = true;
                        }
                        _ => {
                            return Err(bad_request(
                                "files[].data_base64 is not valid base64",
                            ));
                        }
                    }
                }
                if data_base64.len() * 3 / 4 > 2 * 1024 * 1024 {
                    return Err(bad_request("files[].data_base64 exceeds the 2MB limit"));
                }
                let name = file
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let mime = file
                    .get("mime")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let mime = if mime.is_empty() {
                    "application/octet-stream".to_owned()
                } else {
                    mime
                };
                chat_files.push(json!({
                    "uri": format!("data:{mime};base64,{data_base64}"),
                    "name": name,
                    "source": { "type": "inline" },
                }));
            }
        }
    }
    Ok(chat_files)
}

/// Metadata-only file parts persisted with a stored chat message: enough for
/// the fallback history to show what the user attached (name + mime) when the
/// upstream transcript is unavailable, without storing or re-serving the
/// attachment bytes (they already went upstream).
fn stored_chat_file_parts(files: &[Value]) -> Vec<Value> {
    files
        .iter()
        .map(|file| {
            let name = file
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .unwrap_or("attachment");
            let mime = file
                .get("uri")
                .and_then(Value::as_str)
                .and_then(|uri| uri.strip_prefix("data:"))
                .and_then(|rest| rest.split(';').next())
                .filter(|mime| !mime.is_empty())
                .unwrap_or("application/octet-stream");
            json!({
                "type": "file",
                "filename": name,
                "mime": mime,
                "source": { "type": "inline" },
            })
        })
        .collect()
}

/// One card's worth of the board snapshot last sent to a coordinator
/// upstream session. Follow-up turns diff the live board against the
/// stored snapshot and send only the changed cards (a compact delta),
/// instead of re-sending the full snapshot every turn.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CoordinatorCardSnap {
    id: String,
    title: String,
    ticket_key: Option<String>,
    kind: String,
    landing_status: Option<String>,
    landing_commit: Option<String>,
    // Pending-acceptance / stuck-card cues for coordinator judgement:
    // a Ready card with a session that was never seen active may be
    // provably dead (never started), and its dispatched_at/attempts let
    // the coordinator recover it via restart_card.
    session_id: Option<String>,
    dispatched_at: Option<String>,
    session_seen_active: bool,
    attempts: i64,
    agent_slug: Option<String>,
    last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CoordinatorBoardSnapshot {
    /// Cards as fetched. A freshly fetched snapshot transiently carries
    /// `done` cards here so a delta can tell "moved to done" apart from
    /// "deleted"; the formatted and persisted forms omit done cards
    /// entirely (see `done_count`), keeping the snapshot bounded as the
    /// done pile grows. Snapshots loaded from storage never carry done
    /// cards (`from_json` strips any legacy ones).
    cards: Vec<CoordinatorCardSnap>,
    /// Number of done cards omitted from the formatted/persisted
    /// snapshot. Done cards stay addressable by id via the board CLI.
    done_count: usize,
    agents: Vec<String>,
    /// Current per-project ticket-start/landing settings, so coordinator
    /// turns see and can edit them via `update_project_settings`.
    settings: ProjectSettings,
}

impl CoordinatorBoardSnapshot {
    fn effective_done_count(&self) -> usize {
        self.done_count
            .max(self.cards.iter().filter(|c| c.kind == "done").count())
    }

    fn to_json(&self) -> String {
        let cards: Vec<Value> = self
            .cards
            .iter()
            .filter(|card| card.kind != "done")
            .map(|card| {
                json!({
                    "id": card.id,
                    "title": card.title,
                    "ticket_key": card.ticket_key,
                    "kind": card.kind,
                    "landing_status": card.landing_status,
                    "landing_commit": card.landing_commit,
                    "pending_acceptance": card.kind == "ready"
                        && card.session_id.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
                        && !card.session_seen_active,
                    "session_id": card.session_id,
                    "dispatched_at": card.dispatched_at,
                    "attempts": card.attempts,
                    "agent_slug": card.agent_slug,
                    "last_error": card.last_error,
                })
            })
            .collect();
        json!({
            "cards": cards,
            "agents": self.agents,
            "done_count": self.effective_done_count(),
            "settings": self.settings.to_storage_json(),
        })
        .to_string()
    }

    fn from_json(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let mut cards = Vec::new();
        for card in value.get("cards")?.as_array()? {
            cards.push(CoordinatorCardSnap {
                id: card.get("id")?.as_str()?.to_owned(),
                title: card
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                ticket_key: card
                    .get("ticket_key")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|s| !s.trim().is_empty()),
                kind: card
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                landing_status: card
                    .get("landing_status")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|s| !s.trim().is_empty()),
                landing_commit: card
                    .get("landing_commit")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|s| !s.trim().is_empty()),
                session_id: card
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|s| !s.trim().is_empty()),
                dispatched_at: card
                    .get("dispatched_at")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|s| !s.trim().is_empty()),
                session_seen_active: card
                    .get("session_seen_active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                attempts: card.get("attempts").and_then(Value::as_i64).unwrap_or(0),
                agent_slug: card
                    .get("agent_slug")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|s| !s.trim().is_empty()),
                last_error: card
                    .get("last_error")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|s| !s.trim().is_empty()),
            });
        }
        let agents = value
            .get("agents")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        // Legacy snapshots (written before done cards were omitted) may
        // carry done cards and no `done_count`: strip the done cards and
        // fold their number into the count so they are never resurrected
        // into a later snapshot or delta.
        let legacy_done_count = cards.iter().filter(|c| c.kind == "done").count();
        let cards: Vec<CoordinatorCardSnap> = cards
            .into_iter()
            .filter(|card| card.kind != "done")
            .collect();
        let stored_done_count = value
            .get("done_count")
            .and_then(Value::as_u64)
            .map(|count| count as usize);
        let done_count = stored_done_count
            .map(|count| count.max(legacy_done_count))
            .unwrap_or(legacy_done_count);
        let settings = value
            .get("settings")
            .and_then(|raw| {
                apply_project_settings_patch(&ProjectSettings::default(), raw).ok()
            })
            .unwrap_or_default();
        Some(Self {
            cards,
            done_count,
            agents,
            settings,
        })
    }
}

fn coordinator_card_line(card: &CoordinatorCardSnap, note: Option<&str>) -> String {
    let mut line = match &card.ticket_key {
        Some(ticket_key) => format!(
            "- [{}] {} {} \"{}\"",
            card.kind, ticket_key, card.id, card.title
        ),
        None => format!("- [{}] {} \"{}\"", card.kind, card.id, card.title),
    };
    if let Some(status) = &card.landing_status {
        line.push_str(&format!(" landing_status={status}"));
        if let Some(commit) = &card.landing_commit {
            line.push_str(&format!(" landing_commit={commit}"));
        }
    }
    if card.kind == "ready"
        && card
            .session_id
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        && !card.session_seen_active
    {
        line.push_str(&format!(
            " pending_acceptance session={} attempts={}",
            card.session_id.as_deref().unwrap_or_default(),
            card.attempts
        ));
        if let Some(since) = &card.dispatched_at {
            line.push_str(&format!(" since={since}"));
        }
        if let Some(slug) = &card.agent_slug {
            line.push_str(&format!(" agent={slug}"));
        }
        line.push_str(
            " (dispatched but never seen active — if this session is dead/no-output past the acceptance grace, recover it with restart_card)",
        );
    }
    if card.kind == "blocked" {
        if let Some(err) = &card.last_error {
            line.push_str(&format!(" last_error={err}"));
        }
    }
    if let Some(note) = note.filter(|n| !n.trim().is_empty()) {
        line.push_str(&format!(" ({note})"));
    }
    line
}

/// Snapshot card lines for actionable (non-done) cards only, plus a
/// single `+N done, omitted` summary line when any done cards were
/// omitted. Done cards are excluded entirely rather than capped: they
/// need no coordinator action and stay addressable by id via the CLI.
fn coordinator_snapshot_card_lines(snapshot: &CoordinatorBoardSnapshot) -> String {
    let mut out = String::new();
    for card in snapshot.cards.iter().filter(|c| c.kind != "done") {
        out.push_str(&coordinator_card_line(card, None));
        out.push('\n');
    }
    let done_count = snapshot.effective_done_count();
    if done_count > 0 {
        out.push_str(&format!("+{done_count} done, omitted\n"));
    }
    out
}

fn format_coordinator_snapshot_lines(snapshot: &CoordinatorBoardSnapshot) -> String {
    let mut out = String::from("Lists/cards:\n");
    out.push_str(&coordinator_snapshot_card_lines(snapshot));
    out.push_str(&format!("Agents: {}\n", snapshot.agents.join(", ")));
    out.push_str(&format!(
        "Project settings: {}\n",
        snapshot.settings.to_storage_json()
    ));
    out.push_str(&format!(
        "Review workflow settings: {}\n",
        snapshot.settings.review.to_storage_json()
    ));
    out
}

/// Note fragments describing how `card` changed relative to `old`.
fn coordinator_card_changes(old: &CoordinatorCardSnap, card: &CoordinatorCardSnap) -> Vec<String> {
    let mut changes: Vec<String> = Vec::new();
    if old.kind != card.kind {
        if card.kind == "done" {
            changes.push(format!("moved {}->{} (completed)", old.kind, card.kind));
        } else {
            changes.push(format!("moved {}->{}", old.kind, card.kind));
        }
    }
    if old.title != card.title {
        changes.push("title changed".to_owned());
    }
    if old.landing_status != card.landing_status {
        changes.push(format!(
            "landing_status={} (was {})",
            card.landing_status.as_deref().unwrap_or("none"),
            old.landing_status.as_deref().unwrap_or("none")
        ));
    } else if old.landing_commit != card.landing_commit {
        changes.push(format!(
            "landing_commit={}",
            card.landing_commit.as_deref().unwrap_or("none")
        ));
    }
    let was_pending = old.kind == "ready"
        && old.session_id.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
        && !old.session_seen_active;
    let is_pending = card.kind == "ready"
        && card.session_id.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
        && !card.session_seen_active;
    if is_pending && !was_pending {
        changes.push("now pending acceptance (dispatched, never seen active)".to_owned());
    }
    if old.last_error != card.last_error {
        if let Some(err) = &card.last_error {
            changes.push(format!("last_error={err}"));
        }
    }
    changes
}

/// Compact delta lines describing how `current` differs from the
/// snapshot the coordinator last saw: created/deleted/moved/completed
/// cards, retitles and landing changes, plus agent additions/removals.
///
/// `previous` is the persisted (done-omitted) snapshot, while `current`
/// is freshly fetched and still carries its done cards transiently: a
/// card that moved to done is reported once as completed here, and
/// done cards the coordinator already knew about (or that were created
/// directly in done) produce no line at all — the `+N done, omitted`
/// count summary only appears on a full snapshot.
fn coordinator_board_delta_lines(
    previous: &CoordinatorBoardSnapshot,
    current: &CoordinatorBoardSnapshot,
) -> Vec<String> {
    let mut lines = Vec::new();
    for card in current.cards.iter().filter(|c| c.kind != "done") {
        let Some(old) = previous.cards.iter().find(|c| c.id == card.id) else {
            lines.push(coordinator_card_line(card, Some("created")));
            continue;
        };
        let changes = coordinator_card_changes(old, card);
        if !changes.is_empty() {
            lines.push(coordinator_card_line(card, Some(&changes.join("; "))));
        }
    }
    for card in current.cards.iter().filter(|c| c.kind == "done") {
        let Some(old) = previous.cards.iter().find(|c| c.id == card.id) else {
            continue;
        };
        if old.kind == "done" {
            continue;
        }
        let changes = coordinator_card_changes(old, card);
        if !changes.is_empty() {
            lines.push(coordinator_card_line(card, Some(&changes.join("; "))));
        }
    }
    for old in &previous.cards {
        if old.kind == "done" {
            continue;
        }
        if !current.cards.iter().any(|c| c.id == old.id) {
            lines.push(format!(
                "- [deleted] {} \"{}\" (deleted)",
                old.id, old.title
            ));
        }
    }
    if previous.settings != current.settings {
        lines.push(format!(
            "Project settings changed: {}",
            current.settings.to_storage_json()
        ));
    }
    let added_agents: Vec<&str> = current
        .agents
        .iter()
        .map(String::as_str)
        .filter(|slug| !previous.agents.iter().any(|old| old == slug))
        .collect();
    if !added_agents.is_empty() {
        lines.push(format!("Agent added: {}", added_agents.join(", ")));
    }
    let removed_agents: Vec<&str> = previous
        .agents
        .iter()
        .map(String::as_str)
        .filter(|slug| !current.agents.iter().any(|now| now == slug))
        .collect();
    if !removed_agents.is_empty() {
        lines.push(format!("Agent removed: {}", removed_agents.join(", ")));
    }
    lines
}

async fn fetch_coordinator_board_snapshot(
    state: &AppState,
    project_id: &str,
) -> Result<CoordinatorBoardSnapshot, (StatusCode, Json<Value>)> {
    let card_rows = sqlx::query(
        "SELECT c.id AS id, c.title AS title, c.ticket_key AS ticket_key, \
         c.landing_status AS landing_status, c.landing_commit AS landing_commit, \
         c.session_id AS session_id, c.dispatched_at AS dispatched_at, \
         c.session_seen_active AS session_seen_active, c.attempts AS attempts, \
         c.agent_slug AS agent_slug, c.last_error AS last_error, \
         l.kind AS kind FROM cards c \
         JOIN lists l ON l.id = c.list_id WHERE c.project_id = ? \
         ORDER BY l.position ASC, c.position ASC, c.created_at ASC, c.rowid ASC",
    )
    .bind(project_id)
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let cards: Vec<CoordinatorCardSnap> = card_rows
        .iter()
        .map(|row| CoordinatorCardSnap {
            id: row.get::<String, _>("id"),
            title: row.get::<String, _>("title"),
            ticket_key: row
                .try_get::<Option<String>, _>("ticket_key")
                .ok()
                .flatten()
                .filter(|key| !key.trim().is_empty()),
            landing_status: row
                .try_get::<Option<String>, _>("landing_status")
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty()),
            landing_commit: row
                .try_get::<Option<String>, _>("landing_commit")
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty()),
            session_id: row
                .try_get::<Option<String>, _>("session_id")
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty()),
            dispatched_at: row
                .try_get::<Option<String>, _>("dispatched_at")
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty()),
            session_seen_active: row
                .try_get::<Option<i64>, _>("session_seen_active")
                .ok()
                .flatten()
                .map(|v| v != 0)
                .unwrap_or(false),
            attempts: row
                .try_get::<Option<i64>, _>("attempts")
                .ok()
                .flatten()
                .unwrap_or(0),
            agent_slug: row
                .try_get::<Option<String>, _>("agent_slug")
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty()),
            last_error: row
                .try_get::<Option<String>, _>("last_error")
                .ok()
                .flatten()
                .filter(|s| !s.trim().is_empty()),
            kind: row.get::<String, _>("kind"),
        })
        .collect();
    let agent_rows = sqlx::query(
        "SELECT slug FROM agents WHERE project_id = ? ORDER BY created_at ASC, rowid ASC",
    )
    .bind(project_id)
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;
    let agents = agent_rows
        .iter()
        .map(|row| row.get::<String, _>("slug"))
        .collect();
    let done_count = cards.iter().filter(|c| c.kind == "done").count();
    let settings = fetch_project_settings(&state.pool, project_id)
        .await
        .map_err(internal_error)?
        .unwrap_or_default();
    Ok(CoordinatorBoardSnapshot {
        cards,
        done_count,
        agents,
        settings,
    })
}

/// (role, body) pairs of the stored board-side transcript for one local
/// coordinator session, oldest first.
async fn fetch_stored_coordinator_messages(
    state: &AppState,
    project_id: &str,
    local_session_id: &str,
) -> Vec<(String, String)> {
    let rows = sqlx::query(
        "SELECT role, body FROM chat_messages \
         WHERE project_id = ? AND coordinator_session_id = ? \
         ORDER BY created_at ASC, rowid ASC",
    )
    .bind(project_id)
    .bind(local_session_id)
    .fetch_all(&state.pool)
    .await;
    match rows {
        Ok(rows) => rows
            .iter()
            .map(|row| {
                (
                    row.get::<String, _>("role"),
                    row.get::<String, _>("body"),
                )
            })
            .collect(),
        Err(err) => {
            tracing::warn!("failed to load stored coordinator messages: {err}");
            Vec::new()
        }
    }
}

/// Non-ok action errors recorded on the LATEST stored coordinator
/// message of a session, if any (not just `parse_block`: unknown ops,
/// failed applies and capture timeouts too). Surfaced into the next
/// turn's prompt so a malformed block or rejected action is re-emitted
/// instead of ending its turn as if the dropped actions had succeeded
/// (2026-12-13 / 2026-12-14 recurrences). Only the latest message
/// counts: once a clean turn lands, the note stops repeating.
async fn latest_coordinator_action_errors(
    state: &AppState,
    project_id: &str,
    local_session_id: &str,
) -> Option<String> {
    let row = sqlx::query(
        "SELECT actions_json FROM chat_messages \
         WHERE project_id = ? AND coordinator_session_id = ? AND role = 'coordinator' \
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(project_id)
    .bind(local_session_id)
    .fetch_optional(&state.pool)
    .await
    .ok()??;
    let actions_text: String = row.get("actions_json");
    let actions = serde_json::from_str::<Value>(&actions_text)
        .ok()?
        .as_array()?
        .clone();
    let errors: Vec<String> = actions
        .iter()
        .filter_map(|a| {
            let status = a.get("status").and_then(Value::as_str).unwrap_or_default();
            if status.is_empty() || status == "ok" {
                return None;
            }
            let op = a
                .get("op")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("action");
            let detail = a.get("error").and_then(Value::as_str).unwrap_or(status);
            Some(format!("{op}: {detail}"))
        })
        .collect();
    if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    }
}

/// The board snapshot last successfully sent to (and acknowledged by a
/// reply from) this local session's upstream session, if any.
async fn fetch_primed_coordinator_snapshot(
    state: &AppState,
    project_id: &str,
    local_session_id: &str,
) -> Option<CoordinatorBoardSnapshot> {
    let row = sqlx::query(
        "SELECT primed_snapshot_json FROM coordinator_chat_sessions \
         WHERE project_id = ? AND id = ?",
    )
    .bind(project_id)
    .bind(local_session_id)
    .fetch_optional(&state.pool)
    .await;
    match row {
        Ok(Some(row)) => row
            .get::<Option<String>, _>("primed_snapshot_json")
            .and_then(|text| CoordinatorBoardSnapshot::from_json(&text)),
        Ok(None) => None,
        Err(err) => {
            tracing::warn!("failed to load primed coordinator snapshot: {err}");
            None
        }
    }
}

/// Persist the board snapshot the coordinator has now seen (refreshed
/// after its reply's actions were applied, so its own actions are not
/// re-reported as external changes on the next turn). Done cards are
/// omitted from the stored JSON (only their count is kept), so the
/// stored snapshot stays bounded however many cards are done.
/// Best-effort.
async fn persist_primed_coordinator_snapshot(
    state: &AppState,
    project_id: &str,
    local_session_id: &str,
    snapshot: &CoordinatorBoardSnapshot,
) {
    let now = Utc::now().to_rfc3339();
    if let Err(err) = sqlx::query(
        "UPDATE coordinator_chat_sessions \
         SET primed_snapshot_json = ?, primed_at = ? \
         WHERE project_id = ? AND id = ?",
    )
    .bind(snapshot.to_json())
    .bind(&now)
    .bind(project_id)
    .bind(local_session_id)
    .execute(&state.pool)
    .await
    {
        tracing::warn!("failed to persist primed coordinator snapshot: {err}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoordinatorTokenStatus {
    Valid,
    ExpiredOrRevoked,
    Missing,
}

/// Validity of the coordinator session's board token as it stands in
/// the upstream context. A token expiring within five minutes counts
/// as expired: the turn that would straddle the expiry must re-prime
/// instead of failing silently mid-turn.
async fn coordinator_cli_token_status(
    state: &AppState,
    session_id: &str,
) -> CoordinatorTokenStatus {
    let row = sqlx::query(
        "SELECT expires_at, revoked_at FROM api_tokens \
         WHERE session_id = ? AND card_id IS NULL \
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(&state.pool)
    .await;
    match row {
        Ok(Some(row)) => {
            if row.get::<Option<String>, _>("revoked_at").is_some() {
                return CoordinatorTokenStatus::ExpiredOrRevoked;
            }
            let expires_at: String = row.get("expires_at");
            let threshold = (Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
            if expires_at <= threshold {
                CoordinatorTokenStatus::ExpiredOrRevoked
            } else {
                CoordinatorTokenStatus::Valid
            }
        }
        Ok(None) => CoordinatorTokenStatus::Missing,
        Err(err) => {
            tracing::warn!("failed to check coordinator CLI token status: {err}");
            CoordinatorTokenStatus::Missing
        }
    }
}

/// Revoke any unrevoked tokens for this coordinator session and mint a
/// fresh project-scoped one. Best-effort (returns `None` on failure,
/// like the priming path before it).
async fn mint_coordinator_cli_token(
    state: &AppState,
    project_id: &str,
    session_id: &str,
) -> Option<String> {
    let now = Utc::now().to_rfc3339();
    if let Err(err) = sqlx::query(
        "UPDATE api_tokens SET revoked_at = ? \
         WHERE session_id = ? AND revoked_at IS NULL",
    )
    .bind(&now)
    .bind(session_id)
    .execute(&state.pool)
    .await
    {
        tracing::warn!("failed to revoke prior coordinator CLI tokens for session {session_id}: {err}");
        return None;
    }
    match mint_api_token(&state.pool, project_id, None, Some(session_id), None).await {
        Ok(token) => Some(token),
        Err(err) => {
            tracing::warn!("failed to mint coordinator CLI token for session {session_id}: {err}");
            None
        }
    }
}

/// User and assistant texts of an upstream `/message` payload, oldest
/// first (same ordering/extraction as the reply polling).
fn upstream_user_assistant_texts(value: &Value) -> (Vec<String>, Vec<String>) {
    let mut user_texts = Vec::new();
    let mut assistant_texts = Vec::new();
    for item in sorted_message_items(value) {
        let Some(text) = assistant_text_from_item(item) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let is_user = item.get("role").and_then(Value::as_str) == Some("user")
            || item.get("type").and_then(Value::as_str) == Some("user");
        if is_user {
            user_texts.push(text);
        } else if item_is_assistant(item) {
            assistant_texts.push(text);
        }
    }
    (user_texts, assistant_texts)
}

fn first_line_excerpt(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    line.chars().take(max_chars).collect()
}

/// Compare the stored board transcript against the upstream transcript
/// and report divergences that must be surfaced to the coordinator
/// instead of silently trusted. `priming_lost` is set when the
/// upstream context no longer contains the original priming prompt
/// (compaction, reset, or the sliding newest-window dropping it), in
/// which case the coordinator must be fully re-primed.
fn coordinator_transcript_divergence(
    stored: &[(String, String)],
    upstream_user_texts: &[String],
    upstream_assistant_texts: &[String],
    priming_present: bool,
) -> (Vec<String>, bool) {
    let mut notes = Vec::new();
    if stored.is_empty() {
        return (notes, false);
    }
    let mut priming_lost = false;
    if upstream_user_texts.is_empty() && upstream_assistant_texts.is_empty() {
        priming_lost = true;
        notes.push(format!(
            "upstream transcript is empty but the board stores {} message(s) for this session (upstream compaction/reset)",
            stored.len()
        ));
    } else if !priming_present {
        priming_lost = true;
        notes.push(
            "the original priming prompt is no longer in the upstream transcript (compaction or sliding message window)"
                .to_owned(),
        );
    }
    // Last stored coordinator reply must still be visible upstream.
    if let Some((_, body)) = stored
        .iter()
        .rev()
        .find(|(role, body)| role == "coordinator" && !body.trim().is_empty())
    {
        let probe = first_line_excerpt(body, 80);
        if !probe.is_empty()
            && !upstream_assistant_texts
                .iter()
                .any(|text| text.contains(&probe) || probe.contains(&first_line_excerpt(text, 80)))
        {
            notes.push(
                "the last stored coordinator reply is missing from the upstream transcript"
                    .to_owned(),
            );
        }
    }
    // A newer upstream assistant reply with no stored counterpart
    // (e.g. a turn that timed out on capture but completed upstream).
    if let Some(newest) = upstream_assistant_texts.last() {
        let probe = first_line_excerpt(newest, 80);
        let stored_bodies: Vec<&str> = stored
            .iter()
            .filter(|(role, _)| role == "coordinator")
            .map(|(_, body)| body.as_str())
            .collect();
        if !probe.is_empty()
            && !stored_bodies.iter().any(|body| {
                body.contains(&probe) || first_line_excerpt(body, 80) == probe
            })
        {
            notes.push(
                "the upstream transcript has a newer coordinator reply that is not in the stored board messages"
                    .to_owned(),
            );
        }
    }
    (notes, priming_lost)
}

async fn post_coordinator_chat(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    user: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<axum::response::Response, (StatusCode, Json<Value>)> {
    let project_row = sqlx::query("SELECT id, name, directory FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?;
    let Some(project_row) = project_row else {
        return Err(not_found());
    };
    let project_name: String = project_row.get("name");
    let directory: String = project_row.get("directory");

    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if message.trim().is_empty() {
        return Err(bad_request("message is required"));
    }

    // Optional attachments (shared validation with card-session prompts).
    let chat_files = validated_prompt_files(&payload)?;

    // Settings: project-wide (shared by every coordinator session).
    let existing_row = sqlx::query(
        "SELECT provider_id, model_id, variant, agent_slug \
         FROM coordinator_sessions WHERE project_id = ?",
    )
    .bind(&project_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_error)?;
    let (
        stored_provider_id,
        stored_model_id,
        stored_variant,
        stored_agent_slug,
    ) = match existing_row {
        Some(row) => (
            row.get::<Option<String>, _>("provider_id"),
            row.get::<Option<String>, _>("model_id"),
            row.get::<Option<String>, _>("variant"),
            row.get::<Option<String>, _>("agent_slug")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
        ),
        None => (None, None, None, None),
    };
    let desired_agent = stored_agent_slug.as_deref().unwrap_or("build").to_owned();
    // Session: the active local coordinator session (or the one named by
    // an optional `coordinator_session_id`, which is activated first).
    // Reuse its upstream session or create + switch agent + store.
    let requested_local_id = payload
        .get("coordinator_session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let local_session = match &requested_local_id {
        Some(local_id) => {
            let info = fetch_coordinator_session(&state, &project_id, local_id)
                .await?
                .ok_or_else(not_found)?;
            if info.is_active {
                info
            } else {
                activate_coordinator_session(&state, &project_id, local_id).await?
            }
        }
        None => ensure_active_coordinator_session(&state, &project_id).await?,
    };
    let local_session_id = local_session.id.clone();
    let mut created_new_session = false;
    let session_id = match local_session.session_id {
        Some(existing) => existing,
        None => {
            created_new_session = true;
            let resp = state
                .oc_post(
                    "/api/session",
                    &json!({ "location": { "directory": directory } }),
                )
                .await
                .map_err(bad_gateway)?;
            let new_session_id = resp
                .get("data")
                .and_then(|data| data.get("id"))
                .and_then(Value::as_str)
                .or_else(|| resp.get("id").and_then(Value::as_str))
                .or_else(|| {
                    resp.get("data")
                        .and_then(|data| data.get("sessionID"))
                        .and_then(Value::as_str)
                })
                .or_else(|| resp.get("sessionID").and_then(Value::as_str))
                .or_else(|| resp.get("sessionId").and_then(Value::as_str))
                .or_else(|| {
                    resp.get("data")
                        .and_then(|data| data.get("sessionId"))
                        .and_then(Value::as_str)
                })
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| bad_gateway("opencode session response missing id".to_owned()))?
                .to_owned();
            state
                .oc_post(
                    &format!("/api/session/{new_session_id}/agent"),
                    &json!({ "agent": desired_agent.as_str() }),
                )
                .await
                .map_err(bad_gateway)?;
            let now = Utc::now().to_rfc3339();
            sqlx::query(
                "UPDATE coordinator_chat_sessions SET session_id = ?, updated_at = ? \
                 WHERE project_id = ? AND id = ?",
            )
            .bind(&new_session_id)
            .bind(&now)
            .bind(&project_id)
            .bind(&local_session_id)
            .execute(&state.pool)
            .await
            .map_err(internal_error)?;
            sync_coordinator_active_pointer(&state, &project_id, Some(&new_session_id)).await?;
            new_session_id
        }
    };

    // Apply the saved coordinator-chat model (if any) before prompting.
    // A failure here returns 502 before any user/coordinator message is
    // persisted, matching the prompt-failure semantics below.
    if let (Some(provider_id), Some(model_id)) = (&stored_provider_id, &stored_model_id) {
        if !provider_id.trim().is_empty() && !model_id.trim().is_empty() {
            state
                .oc_post(
                    &format!("/api/session/{session_id}/model"),
                    &coordinator_chat_model_body(
                        provider_id,
                        model_id,
                        stored_variant.as_deref(),
                    ),
                )
                .await
                .map_err(bad_gateway)?;
        }
    }

    // Apply the saved coordinator-chat agent on an existing session
    // (like the model switch above): the stored slug when set, else
    // the built-in "build" agent. A freshly created session was
    // already switched at creation time. A failure returns 502
    // before any message is persisted.
    if !created_new_session {
        state
            .oc_post(
                &format!("/api/session/{session_id}/agent"),
                &json!({ "agent": desired_agent.as_str() }),
            )
            .await
            .map_err(bad_gateway)?;
    }

    // Baseline snapshot before prompting. Anchor to message ids/timestamps
    // (not a text count): the upstream `/message` endpoint is a sliding
    // newest-window, so old assistant texts drop out mid-turn.
    let baseline_value = state
        .oc_get_value(&format!("/api/session/{session_id}/message"))
        .await
        .map_err(bad_gateway)?;
    let baseline = ReplyBaseline::from_value(&baseline_value);

    // Context strategy (OPENCO-35 follow-up): the full system prompt is
    // sent only when the upstream session is new or has lost its
    // priming turn (compaction/reset, or the sliding newest-window
    // dropping it). Ordinary follow-ups instead receive a compact
    // DELTA of board changes since the snapshot stored after the last
    // successful turn (created/moved/completed cards, landing and
    // agent changes), a compact fresh snapshot when no stored snapshot
    // or a transcript divergence makes a delta impossible, and a fresh
    // board-CLI token when the primed token has expired/been revoked
    // (24h TTL) — so a long conversation never acts on a stale board
    // or a silently-dead token, without re-sending the full prompt.
    let stored_messages =
        fetch_stored_coordinator_messages(&state, &project_id, &local_session_id).await;
    let previous_action_errors =
        latest_coordinator_action_errors(&state, &project_id, &local_session_id).await;
    let (upstream_user_texts, upstream_assistant_texts) =
        upstream_user_assistant_texts(&baseline_value);
    let priming_present = upstream_user_texts
        .iter()
        .any(|text| text.contains("You are the board coordinator"));
    let (divergence_notes, priming_lost) = coordinator_transcript_divergence(
        &stored_messages,
        &upstream_user_texts,
        &upstream_assistant_texts,
        priming_present,
    );
    let full_prime = created_new_session
        || message_items(&baseline_value).is_empty()
        || priming_lost;

    let board_snapshot = fetch_coordinator_board_snapshot(&state, &project_id).await?;
    let previous_snapshot =
        fetch_primed_coordinator_snapshot(&state, &project_id, &local_session_id).await;

    // Token: mint on a full prime (as before) and whenever the primed
    // token is expired, revoked or missing — a follow-up after the
    // 24h TTL re-primes credentials and says so in the prompt below.
    // A still-valid token is left alone (no churn on ordinary turns).
    let token_status = coordinator_cli_token_status(&state, &session_id).await;
    let token_expiry_note = !full_prime && token_status != CoordinatorTokenStatus::Valid;
    let coordinator_cli_token: Option<String> = if full_prime
        || token_status != CoordinatorTokenStatus::Valid
    {
        mint_coordinator_cli_token(&state, &project_id, &session_id).await
    } else {
        None
    };

    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            uri.authority()
                .map(|authority| authority.as_str().trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "localhost:8787".to_owned());

    // Build prompt with board context.
    let mut prompt = String::new();
    if full_prime {
        prompt.push_str(
            "You are the board coordinator. Help the user manage this board and respond naturally. \
             To create/update/move/assign/comment/delete cards include exactly one fenced block \
             in this exact shape:\n\
             ```board-actions\n\
             {\"actions\":[{\"op\":\"create_card\",\"title\":\"Fix login bug\",\"list_kind\":\"backlog\",\"description\":\"...\",\"priority\":\"high\",\"labels\":[\"bug\"]}]}\n\
             ```\n\
             Each action is a flat JSON object with an \"op\" field; never use the nested \
             {\"create_card\":{...}} shape (operation name as an object key). Ops: \
             create_card{title,list_kind?,description?,priority?,labels?,provider_id?,model_id?,variant?,pinned_agent_id?}, \
             update_card{card_id,...}, move_card{card_id,to}, \
             assign_agent{card_id,agent_slug}, \
             assign_model{card_id,provider_id,model_id,variant?} (or model:\"provider/model#variant\"; nulls clear the ticket's model pick), \
             restart_card{card_id,reason?,force?} (coordinator recovery for a provably stuck card — Ready-pending-acceptance whose session never started, or Blocked with a dead session: clears the pin/model to the default build agent, abandons the old session, posts an explanation comment and moves the card to Ready for redispatch; use it yourself without asking the user when the session is provably dead, but ask the user first when the cause is ambiguous or the card keeps failing — attempts>=3 requires force:true), \
             add_comment{card_id,body,send_to_agent?} (delivers to the card's active session and marks the comment sent — automatically when the card is in_progress with a session; set send_to_agent:true to also deliver from review/ready-with-session, or send_to_agent:false for an explicitly human-facing comment that stays unsent for the \"Send to agent\" button), \
             delete_card{card_id}, \
             mark_landed{card_id,landing_commit?,landing_branch?,reason?} (use when automatic landing failed but the work actually landed in another commit, e.g. merged or cherry-picked by hand: flips the card's landing pill to Landed, records the commit/branch and moves the card to Done — Approve starts the board landing job itself, it does not trigger you or the card agent to hand-land, so never promise a manual rebase/merge/push on approval; mark_landed is only this human-directed correction for work that has already landed), \
             update_landing_status{card_id,landing_status,landing_commit?,landing_branch?,reason?} (landing_status is \"landed\", \"failed\" or null to clear the pill), \
             update_project_settings{ticket_start?:{worktree?:\"opencode\"|\"none\",branch?:\"none\"|\"ticket\",branch_template?:string,prompt?:\"none\"|\"commit\",auto_finalize?:\"none\"|\"commit\",commit_message?:string,pre_worktree_command?:string,default_agent?:string},landing?:{strategy?:\"merge\"|\"squash\"|\"rebase-ff\"|\"mark-done-only\"|null,test_commands?:[string],conflict_policy?:string,require_clean_worktree?:bool,require_commits_ahead?:bool,pre_landing_command?:string},review?:{mode?:\"human\"|\"ai\"|\"hybrid\",reviewer_agent?:string,reviewer_agent_slug?:string,reviewer_provider_id?:string,reviewer_model?:string,reviewer_variant?:string,prompt?:string,context?:\"transcript\"|\"fresh\",on_request_changes?:\"auto\"|\"human\",request_changes?:\"auto\"|\"human\",max_rounds?:number,auto_approve?:bool},use_defaults?:true} (project-wide persisted configuration; defaults are permissive/no git side effects; landing strategy null/empty falls back to local .opencode/landing.md / AGENTS.md discovery and optional landing.pre_landing_command runs arbitrary shell commands in main before preflight/merge; review mode defaults to human (current human gate), ai runs an AI reviewer on Review and auto-lands approved cards when auto_approve is true, hybrid keeps final human approval; on_request_changes auto-sends feedback to the card session up to max_rounds then leaves for human; saving settings acknowledges the first-run landing/workflow setup prompts, saving a review section acknowledges the first-review review prompt, and use_defaults:true records use of discovered defaults including human review; partial updates preserve other fields; update_review_settings is an alias for review-only updates). \
             Valid list_kind values backlog,ready,in_progress,review,done,blocked.\n",
        );
        prompt.push_str(&format!("Project: {project_name} ({directory})\n"));
        prompt.push_str(&format_coordinator_snapshot_lines(&board_snapshot));
        prompt.push_str(&format!(
            "Board URL: http://{host}/ — share this link with the user when they ask for a link to the board.\n"
        ));
        if token_status == CoordinatorTokenStatus::ExpiredOrRevoked && !stored_messages.is_empty() {
            prompt.push_str(
                "Board CLI token update: your previous board CLI token has expired or been revoked \
                 (tokens last 24h), so it no longer works; use the fresh token below instead.\n",
            );
        }
        if let Some(cli_token) = &coordinator_cli_token {
            prompt.push_str(&board_context_block(
                "http://127.0.0.1:8787",
                cli_token,
                None,
                &project_id,
            ));
            prompt.push_str(&format!(
                "The board CLI token above is for read-only inspection during a turn \
                 (BOARD_TOKEN={cli_token} BOARD_URL=http://127.0.0.1:8787 board list/get). \
                 Do not use the board CLI mid-turn to create, update, move (board move <card-id> ready), \
                 assign or comment on cards — and do not use board mark-landed <card-id> --commit <hash> \
                 mid-turn either; use the mark_landed board-actions op above instead — and do not repeat \
                 a CLI mutation in your board-actions block: \
                 perform each card mutation exactly once, in the single end-of-turn board-actions block \
                 described above. Using both paths for the same outcome posts duplicate comments/cards.\n"
            ));
        }
        if !stored_messages.is_empty() {
            // Re-prime after compaction/reset/session switch: say what
            // the board retained and what upstream may have lost, and
            // surface any stored-vs-upstream divergence.
            prompt.push_str(&format!(
                "Context note: this coordinator session was re-primed with the current board snapshot above \
                 because the upstream context was compacted/reset or its priming turn is no longer in the \
                 upstream transcript. Retained: the board still stores {} earlier chat message(s) for this \
                 session, and the snapshot above is the current board state. Lost: earlier upstream-only \
                 context (including the original priming turn) may no longer be available to you upstream; \
                 do not rely on remembering details that are not in this prompt or the retained transcript.\n",
                stored_messages.len()
            ));
            if !divergence_notes.is_empty() {
                prompt.push_str(&format!(
                    "Transcript divergence detected (stored board messages vs upstream transcript): {}. \
                     The fresh snapshot above replaces any stale upstream board state.\n",
                    divergence_notes.join("; ")
                ));
            }
        }
    } else {
        // Follow-up turn: compact delta (or fresh snapshot) only — no
        // system prompt resend. With no changes, a valid token and no
        // divergence this stays empty, exactly as before OPENCO-35.
        let delta_lines = previous_snapshot.as_ref().map(|previous| {
            coordinator_board_delta_lines(previous, &board_snapshot)
        });
        let mut followup_context = String::new();
        if !divergence_notes.is_empty() {
            followup_context.push_str(&format!(
                "Transcript divergence detected and reconciled: stored board messages and the upstream \
                 transcript disagree ({}). A compact fresh board snapshot follows instead of a delta; \
                 trust it over any earlier upstream board state.\n",
                divergence_notes.join("; ")
            ));
            followup_context.push_str(&format_coordinator_snapshot_lines(&board_snapshot));
        } else {
            match &delta_lines {
                Some(lines) if !lines.is_empty() => {
                    followup_context.push_str(
                        "Board changes since your last turn (delta):\n",
                    );
                    for line in lines {
                        followup_context.push_str(line);
                        followup_context.push('\n');
                    }
                }
                Some(_) => {}
                None => {
                    followup_context.push_str(
                        "Board snapshot (no stored snapshot from your last turn, so a compact fresh \
                         snapshot is sent instead of a delta; the coordinator instructions from \
                         earlier in this session are unchanged):\n",
                    );
                    // Avoid the "Lists/cards:" full-snapshot header here:
                    // the lines below are the same compact card lines
                    // (done cards omitted, with the count summary).
                    followup_context.push_str(&coordinator_snapshot_card_lines(&board_snapshot));
                    followup_context.push_str(&format!(
                        "Agents: {}\n",
                        board_snapshot.agents.join(", ")
                    ));
                }
            }
            // Always carry the current project settings (including
            // ticket_start.default_agent) so a follow-up never acts on a
            // stale default agent or workflow configuration.
            followup_context.push_str(&format!(
                "Project settings: {}\n",
                board_snapshot.settings.to_storage_json()
            ));
        }
        if token_expiry_note {
            followup_context.push_str(
                "Board CLI token update: your previous board CLI token has expired or been revoked \
                 (tokens last 24h), so continued use of it would fail; it no longer works. \
                 Use this fresh token instead:\n",
            );
            if let Some(cli_token) = &coordinator_cli_token {
                followup_context.push_str(&board_context_block(
                    "http://127.0.0.1:8787",
                    cli_token,
                    None,
                    &project_id,
                ));
                followup_context.push_str(&format!(
                    "BOARD_TOKEN={cli_token} BOARD_URL=http://127.0.0.1:8787 board list/get for \
                     read-only inspection only. Do not use the board CLI mid-turn to mutate cards \
                     (board move/create/comment): perform each mutation exactly once in your \
                     end-of-turn board-actions block.\n"
                ));
            }
        }
        prompt.push_str(&followup_context);
    }
    if let Some(error) = &previous_action_errors {
        prompt.push_str(&format!(
            "\nSystem note: the previous coordinator reply had board-actions that did not apply \
             ({error}). Only actions reported as ok in that reply were applied; the failed \
             action(s) were dropped and not retried automatically. If the intended operation is \
             still needed, re-emit the board-actions block in this reply as valid JSON with flat \
             {{\"op\":\"...\",...}} actions (never a nested {{\"create_card\":{{...}}}} shape); \
             avoid literal triple backticks inside string values.\n"
        ));
    }
    // Board-added context is returned separately so the UI can attach it to
    // the optimistic user turn as a system note (it is never part of the
    // user's own message bubble).
    let system_context = prompt.trim().to_owned();
    prompt.push_str(&format!("\nUser message: {message}"));

    let delivery = validated_delivery(&payload)?;
    let mut prompt_body = serde_json::Map::new();
    prompt_body.insert("text".to_owned(), json!(prompt));
    if !chat_files.is_empty() {
        prompt_body.insert("files".to_owned(), json!(chat_files));
    }
    if let Some(delivery) = delivery {
        prompt_body.insert("delivery".to_owned(), json!(delivery));
    }
    // Durable turn FIRST: the pending row (ids + pre-prompt baseline)
    // exists before the upstream prompt, so a timed-out or disconnected
    // capture is never orphaned — the coordinator tick reconciles it.
    let turn_id = uuid::Uuid::new_v4().to_string();
    let turn_created_at = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO coordinator_turns \
         (id, project_id, coordinator_session_id, upstream_session_id, user_message_id, \
          baseline_json, status, reply_text, actions_json, error, attempts, unchanged_polls, \
          last_snapshot, lease_until, created_at, updated_at, completed_at) \
         VALUES (?, ?, ?, ?, NULL, ?, 'pending', '', '[]', NULL, 0, 0, NULL, NULL, ?, ?, NULL)",
    )
    .bind(&turn_id)
    .bind(&project_id)
    .bind(&local_session_id)
    .bind(&session_id)
    .bind(serde_json::to_string(&baseline.to_json()).unwrap_or_else(|_| "{}".to_owned()))
    .bind(&turn_created_at)
    .bind(&turn_created_at)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    let prompt_response = match state
        .oc_post(
            &format!("/api/session/{session_id}/prompt"),
            &Value::Object(prompt_body),
        )
        .await
    {
        Ok(value) => value,
        Err(err) => {
            let (status, body) = bad_gateway(err);
            let now = Utc::now().to_rfc3339();
            let _ = sqlx::query(
                "UPDATE coordinator_turns SET status = 'failed', error = ?, updated_at = ? \
                 WHERE id = ?",
            )
            .bind(
                body.0
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("prompt failed")
                    .to_owned(),
            )
            .bind(&now)
            .bind(&turn_id)
            .execute(&state.pool)
            .await;
            return Err((status, body));
        }
    };
    // The upstream admission id ties the optimistic user bubble to the
    // durable echo (and is what an inbox-aware upstream queues the
    // prompt under). Missing ids are tolerated: the board turn id is
    // still a durable admission handle for the UI.
    let upstream_message_id = coordinator_admission_id(&prompt_response);

    // Persist the user message now that the prompt succeeded. Attachment
    // metadata (never the bytes) rides along so the stored-history fallback
    // still shows files when the upstream transcript fetch fails.
    let user_message_id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let stored_user_parts = stored_chat_file_parts(&chat_files);
    sqlx::query(
        "INSERT INTO chat_messages \
         (id, project_id, coordinator_session_id, role, author_id, author_name, body, actions_json, parts_json, created_at) \
         VALUES (?, ?, ?, 'user', ?, ?, ?, '[]', ?, ?)",
    )
    .bind(&user_message_id)
    .bind(&project_id)
    .bind(&local_session_id)
    .bind(&user.id)
    .bind(&user.name)
    .bind(&message)
    .bind(serde_json::to_string(&stored_user_parts).unwrap_or_else(|_| "[]".to_owned()))
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    sqlx::query(
        "UPDATE coordinator_turns SET user_message_id = ?, upstream_message_id = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(&user_message_id)
    .bind(&upstream_message_id)
    .bind(&now)
    .bind(&turn_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;
    // Seed the session title from its first user message and bump activity.
    let title_seed = truncate_session_label(message.trim(), 60);
    sqlx::query(
        "UPDATE coordinator_chat_sessions \
         SET title = CASE WHEN title IS NULL OR trim(title) = '' THEN ? ELSE title END, \
             updated_at = ? \
         WHERE id = ?",
    )
    .bind(&title_seed)
    .bind(&now)
    .bind(&local_session_id)
    .execute(&state.pool)
    .await
    .map_err(internal_error)?;

    publish_json(
        &state,
        json!({
            "type": "chat_message",
            "project_id": project_id,
            "session_id": session_id,
            "coordinator_session_id": local_session_id,
            "system_context": &system_context,
        }),
    );

    // Poll for a new assistant reply beyond the baseline. Stream partial
    // text over WS as it changes. A multi-step reply (status text ->
    // tool call -> follow-up text) may go quiet (no new TEXT) for a long
    // tool/thinking gap — including a tool executing inside the SAME
    // item as the status text, where text and item counts do not
    // change at all (live bug: the reply was truncated to the first
    // step and its later board-actions dropped). So stability alone
    // never finishes a reply whose newest step is still in flight.
    // Completion requires at least one new assistant text plus any of:
    // the session leaving `GET /api/session/active`; a real-v2
    // terminal marker (new trailing `type:"idle"` item, or the newest
    // step's `finish:"stop"`); or the stability fallback (snapshot
    // unchanged >= 8 polls ≈ 2 s) when the active fetch is
    // unavailable/unrecognised or the step carries no progress
    // signals, extended to >= 40 polls for real-shaped steps still
    // listed active. The final reply is ALL new assistant texts since
    // the baseline joined with "\n".
    //
    // Capture deadline (2026-12-13 recurrence): `chat_reply_timeout_secs`
    // is an IDLE deadline, not a fixed budget from prompt start. Every
    // observed progress signal (new/changed assistant texts or parts —
    // a new step, a tool call completing, reasoning streaming) resets
    // it, so a long legitimate tool-using turn that keeps progressing
    // is captured whole instead of being truncated at 60s and only
    // reconciled ~a minute later. A hard cap of 10x the idle timeout
    // bounds the total wait; expiry then means genuinely stuck/dead
    // (or beyond the bound) and surfaces as `capture_timeout`.
    let idle_timeout = std::time::Duration::from_secs(state.chat_reply_timeout_secs);
    let capture_started = tokio::time::Instant::now();
    let hard_deadline = capture_started + idle_timeout.saturating_mul(10);
    let mut deadline = capture_started + idle_timeout;
    let mut reply_raw: Option<String> = None;
    let mut last_partial = String::new();
    // Full upstream parts/items of the turn as last seen: streamed
    // live via `chat_partial` and persisted (parts_json) with the
    // coordinator message so reloads render tool/reasoning/step
    // history without depending on the upstream transcript fetch.
    let mut captured_parts: Vec<Value> = Vec::new();
    let mut last_partial_signature = String::new();
    let mut previous_snapshot: Option<String> = None;
    let mut unchanged_polls: usize = 0;
    loop {
        // Bounded fetch: a hung upstream GET must not stall the loop
        // past the deadline (the deadline is only checked between
        // iterations); a timeout is treated like a failed poll.
        let fetched = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            state.oc_get_value(&format!("/api/session/{session_id}/message")),
        )
        .await;
        if let Ok(Ok(value)) = fetched {
            // Identify this turn's texts by message identity, not by a
            // count: the upstream window drops old items while a long
            // multi-step reply streams (see `ReplyBaseline`).
            let new_texts = assistant_texts_since(&value, &baseline);
            // Capture the full parts/items of this turn from the same
            // snapshot (no extra upstream fetch) and stream them live
            // whenever they change — including tool/reasoning progress
            // that arrives before, or without, any new text. `text`
            // stays for backwards compatibility.
            let new_items = assistant_items_since(&value, &baseline);
            let new_parts = assistant_parts_since(&value, &baseline);
            if !new_parts.is_empty() {
                captured_parts = new_parts.clone();
            }
            let joined_text = new_texts.join("\n");
            let partial_signature = format!(
                "{joined_text}\n{}",
                serde_json::to_string(&new_parts).unwrap_or_default()
            );
            if (!new_parts.is_empty() || !new_texts.is_empty())
                && partial_signature != last_partial_signature
            {
                publish_json(
                    &state,
                    json!({
                        "type": "chat_partial",
                        "project_id": project_id,
                        "session_id": session_id,
                        "coordinator_session_id": local_session_id,
                        "text": joined_text,
                        "parts": new_parts,
                        "messages": new_items,
                    }),
                );
                last_partial_signature = partial_signature;
                // Progress: reset the idle capture deadline (bounded by
                // the hard cap), however long the turn has been running.
                deadline = (tokio::time::Instant::now() + idle_timeout).min(hard_deadline);
                if !joined_text.is_empty() {
                    // Durable progress (OPENCO-51): a reload (or the
                    // background reconciler after a restart) sees the
                    // turn moving; parts ride along in chat_partial above.
                    let progress_now = Utc::now().to_rfc3339();
                    let _ = sqlx::query(
                        "UPDATE coordinator_turns SET reply_text = ?, updated_at = ? \
                         WHERE id = ?",
                    )
                    .bind(&joined_text)
                    .bind(&progress_now)
                    .bind(&turn_id)
                    .execute(&state.pool)
                    .await;
                    last_partial = joined_text.clone();
                }
            }
            if !new_texts.is_empty() {
                let joined = joined_text;
                let snapshot = chat_messages_snapshot(&value, &joined);
                if !new_texts.is_empty() && previous_snapshot.as_ref() == Some(&snapshot) {
                    unchanged_polls += 1;
                } else {
                    unchanged_polls = 0;
                    // Snapshot changed (finish/tool status/step): also
                    // progress the parts signature may not capture.
                    deadline = (tokio::time::Instant::now() + idle_timeout).min(hard_deadline);
                }
                previous_snapshot = Some(snapshot);
                if !joined.is_empty() {
                    // Newest assistant step overall (same ordering as
                    // the texts): its finish/tool/completion signals
                    // describe whether THIS turn is still running.
                    // Terminal markers are checked BEFORE the active
                    // fetch so a slow/hung active call can never delay
                    // recognising a finished turn.
                    let newest_step = sorted_assistant_items(&value).last().copied();
                    let in_flight = newest_step.is_some_and(assistant_step_in_flight);
                    // A terminal marker never ends the turn while the
                    // newest step is still in flight — see
                    // `assistant_turn_terminal`.
                    let terminal = assistant_turn_terminal(newest_step, &value, &baseline);
                    if terminal {
                        reply_raw = Some(joined);
                        break;
                    }
                    let active = fetch_active_set(&state).await;
                    let session_left = matches!(&active, Some(set) if !set.contains(&session_id));
                    let has_signals =
                        newest_step.is_some_and(assistant_step_has_progress_signals);
                    // Never finish while the newest step is in flight —
                    // not on the session leaving the active set (it can
                    // lag/vanish between steps) and not on stability.
                    // When the active set is recognised and still lists
                    // the session, a plain completed text step carries
                    // no progress signals yet more steps may follow
                    // after a long thinking gap, so the short stability
                    // window only applies when the active fetch is
                    // unavailable (legacy upstreams); otherwise require
                    // the extended window.
                    let stability = !in_flight
                        && unchanged_polls >= 8
                        && match &active {
                            None => !has_signals || unchanged_polls >= 40,
                            Some(_) => unchanged_polls >= 40,
                        };
                    if (session_left && !in_flight) || stability {
                        reply_raw = Some(joined);
                        break;
                    }
                }
            } else {
                previous_snapshot = None;
                unchanged_polls = 0;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    // On deadline, never silently drop a captured reply: take one
    // final snapshot (the completed turn may have landed just after
    // the last poll) and, if any new assistant text was captured,
    // persist it — applying any board-actions it carries — with a
    // visible `capture_timeout` error chip when the turn had not
    // reached a terminal marker. A turn with no captured text at all is
    // NOT a 504 dead end: it stays pending and is completed later by the
    // background reconciler.
    let mut capture_timed_out = false;
    let reply_raw = match reply_raw {
        Some(reply_raw) => reply_raw,
        None => {
            let mut captured = last_partial.clone();
            let mut completed_on_final_fetch = false;
            if let Ok(Ok(value)) = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                state.oc_get_value(&format!("/api/session/{session_id}/message")),
            )
            .await
            {
                let final_texts = assistant_texts_since(&value, &baseline);
                // Refresh captured parts from the final snapshot so a
                // timed-out turn persists the latest tool/step history.
                let final_parts = assistant_parts_since(&value, &baseline);
                if !final_parts.is_empty() {
                    captured_parts = final_parts;
                }
                if !final_texts.is_empty() {
                    captured = final_texts.join("\n");
                    let newest_step = sorted_assistant_items(&value).last().copied();
                    completed_on_final_fetch =
                        assistant_turn_terminal(newest_step, &value, &baseline);
                }
            }
            if captured.trim().is_empty() {
                tracing::warn!(
                    session_id = %session_id,
                    baseline_texts = baseline.assistant_texts,
                    timeout_secs = state.chat_reply_timeout_secs,
                    "coordinator chat reply timed out; the pending turn stays reconcilable"
                );
                let _ = sqlx::query(
                    "UPDATE coordinator_turns SET attempts = attempts + 1, updated_at = ? \
                     WHERE id = ?",
                )
                .bind(Utc::now().to_rfc3339())
                .bind(&turn_id)
                .execute(&state.pool)
                .await;
                return Ok((
                    StatusCode::ACCEPTED,
                    Json(json!({
                        "status": "pending",
                        "turn_id": turn_id,
                        "user_message_id": user_message_id,
                        "upstream_message_id": upstream_message_id,
                        "reply": Value::Null,
                        "actions_applied": [],
                        "session_id": session_id,
                        "coordinator_session_id": local_session_id,
                        "system_context": system_context.clone(),
                    })),
                )
                    .into_response());
            }
            capture_timed_out = !completed_on_final_fetch;
            if capture_timed_out {
                tracing::warn!(
                    session_id = %session_id,
                    timeout_secs = state.chat_reply_timeout_secs,
                    "coordinator chat reply capture timed out with a partial reply; persisting the captured text and its actions with a capture_timeout chip"
                );
            }
            captured
        }
    };

    let finalized =
        finalize_coordinator_turn(&state, &turn_id, &reply_raw, !capture_timed_out, &captured_parts).await?;
    let (reply_text, actions_applied) = match finalized {
        Some(finalized) => (finalized.reply_text, finalized.actions),
        None => {
            // Another path (the reconciler) already finalized this turn:
            // report the persisted state instead of applying anything
            // a second time.
            let row = sqlx::query(
                "SELECT reply_text, actions_json FROM coordinator_turns WHERE id = ?",
            )
            .bind(&turn_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal_error)?;
            match row {
                Some(row) => {
                    let reply_text: String = row.get("reply_text");
                    let actions_text: String = row.get("actions_json");
                    let actions = serde_json::from_str::<Value>(&actions_text)
                        .ok()
                        .and_then(|value| value.as_array().cloned())
                        .unwrap_or_default();
                    (reply_text, actions)
                }
                None => (reply_raw.clone(), Vec::new()),
            }
        }
    };

    // Union with OPENCO-50: its post-turn insert/publish is dropped here
    // because OPENCO-51's finalize_coordinator_turn already inserts the
    // coordinator message exactly once (and updates/publishes); only
    // OPENCO-50's primed-snapshot refresh is kept.
    // Refresh the primed snapshot now that this turn's actions are
    // applied: the next turn's delta is computed against the board as
    // the coordinator last saw it (its own actions included), so only
    // genuinely external changes are reported then.
    match fetch_coordinator_board_snapshot(&state, &project_id).await {
        Ok(fresh_snapshot) => {
            persist_primed_coordinator_snapshot(
                &state,
                &project_id,
                &local_session_id,
                &fresh_snapshot,
            )
            .await;
        }
        Err(err) => {
            tracing::warn!("failed to refresh primed coordinator snapshot: {err:?}");
        }
    }

    Ok((
        StatusCode::OK,
        Json(json!({
            "reply": reply_text,
            "parts": captured_parts,
            "actions_applied": actions_applied,
            "turn_id": turn_id,
            "user_message_id": user_message_id,
            "upstream_message_id": upstream_message_id,
            "session_id": session_id,
            "coordinator_session_id": local_session_id,
            "system_context": system_context,
        })),
    )
        .into_response())
}

fn internal_error(err: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    tracing::error!("internal error: {err}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "internal server error" })),
    )
}

pub async fn build_app(config: Config) -> anyhow::Result<Router> {
    let options = SqliteConnectOptions::from_str(&config.database_url)
        .map_err(|err| anyhow::anyhow!("invalid database url: {err}"))?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true);

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;

    sqlx::migrate!("./migrations").run(&pool).await?;

    // Bounded upstream requests: the coordinator-chat poll loop must
    // never stall forever on one hung GET (its deadline check only
    // runs between iterations).
    let oc_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    // Separate client for the long-lived SSE relay: no total request timeout
    // (it would abort the streaming body every 15s), only a connect timeout.
    let oc_event_client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()?;
    let opencode_url = config.opencode_url.trim().trim_end_matches('/').to_owned();
    // URL advertised to dispatched agents for the `board` CLI. The board's
    // own listen port is only known to `main`, which sets BOARD_URL from
    // PORT when unset; honour an explicit public URL otherwise.
    let board_url = std::env::var("BOARD_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("BOARD_PUBLIC_URL")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| {
            let port = std::env::var("PORT")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "8787".to_owned());
            format!("http://127.0.0.1:{port}")
        })
        .trim()
        .trim_end_matches('/')
        .to_owned();

    let (tx, _rx) = broadcast::channel::<String>(256);

    let state = AppState {
        pool,
        cookie_secure: config.cookie_secure,
        project_roots: config.project_roots,
        oc_client,
        oc_event_client,
        opencode_url,
        opencode_password: config.opencode_password,
        coordinator_enabled: config.coordinator_enabled,
        coordinator_interval_secs: config.coordinator_interval_secs,
        acceptance_timeout_secs: config.acceptance_timeout_secs,
        acceptance_grace_secs: config.acceptance_grace_secs,
        review_timeout_secs: config.review_timeout_secs,
        review_poll_interval_ms: config.review_poll_interval_ms,
        chat_reply_timeout_secs: config.chat_reply_timeout_secs,
        board_url,
        tx,
        landing_test_command: config.landing_test_command,
        landing_lock: Arc::new(tokio::sync::Mutex::new(())),
    };

    {
        let relay_state = state.clone();
        tokio::spawn(async move {
            relay_opencode_events(relay_state).await;
        });
    }

    if state.coordinator_enabled {
        let loop_state = state.clone();
        let interval_secs = state.coordinator_interval_secs.max(1);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
            loop {
                interval.tick().await;
                let (dispatched, completed, failed, accepted) = coordinator_tick(&loop_state).await;
                if dispatched + completed + failed + accepted > 0 {
                    tracing::info!(
                        dispatched,
                        completed,
                        failed,
                        accepted,
                        "coordinator tick completed"
                    );
                }
            }
        });
    }

    Ok(Router::new()
        .route("/", get(serve_index))
        .route("/app.js", get(serve_app_js))
        .route("/style.css", get(serve_style_css))
        .route("/healthz", get(healthz))
        .route("/api/ws", get(ws_handler))
        .route("/api/auth/setup-status", get(setup_status))
        .route("/api/auth/bootstrap", post(bootstrap))
        .route("/api/auth/login", post(login))
        .route("/api/auth/me", get(me))
        .route("/api/auth/logout", post(logout))
        .route("/api/users", get(list_users).post(create_user))
        .route("/api/opencode/health", get(opencode_health))
        .route("/api/opencode/commands", get(list_opencode_commands))
        .route("/api/opencode/default-model", get(opencode_default_model))
        .route("/api/projects", get(list_projects).post(create_project))
        .route("/api/projects/sync", post(sync_projects))
        .route("/api/board", get(get_all_projects_board))
        .route("/api/board/all", get(get_all_projects_board))
        .route("/api/all-projects/board", get(get_all_projects_board))
        .route("/api/projects/board", get(get_all_projects_board))
        .route("/api/projects/{id}/board", get(get_board))
        .route(
            "/api/projects/{id}/settings",
            get(get_project_settings)
                .put(put_project_settings)
                .patch(patch_project_settings)
                .post(put_project_settings),
        )
        .route(
            "/api/projects/{id}/config",
            get(get_project_settings)
                .put(put_project_settings)
                .patch(patch_project_settings)
                .post(put_project_settings),
        )
        .route("/api/lists/{id}", patch(patch_list))
        .route(
            "/api/projects/{id}/opencode/agents",
            get(project_opencode_agents),
        )
        .route(
            "/api/projects/{id}/opencode/models",
            get(project_opencode_models),
        )
        .route(
            "/api/projects/{id}/opencode/providers",
            get(project_opencode_providers),
        )
        .route("/api/projects/{id}/opencode/files", get(project_opencode_files))
        .route(
            "/api/projects/{id}/coordinator-command",
            post(post_coordinator_command),
        )
        .route(
            "/api/projects/{id}/coordinator-chat",
            post(post_coordinator_chat).delete(clear_coordinator_chat),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/messages",
            get(get_coordinator_chat_messages),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/transcript",
            get(get_coordinator_chat_transcript),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/settings",
            get(get_coordinator_chat_settings).put(put_coordinator_chat_settings),
        )
        .route(
            "/api/projects/{id}/landing-setup",
            get(get_project_settings).post(post_project_landing_setup),
        )
        .route(
            "/api/projects/{id}/workflow-setup",
            get(get_project_settings).post(post_project_workflow_setup),
        )
        .route(
            "/api/projects/{id}/review-setup",
            get(get_project_settings).post(post_project_workflow_setup),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/interrupt",
            post(interrupt_coordinator_chat),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/inbox",
            get(get_coordinator_chat_inbox),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/inbox/{itemId}/cancel",
            post(post_coordinator_chat_inbox_cancel),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/sessions",
            get(get_coordinator_chat_sessions).post(post_new_coordinator_chat_session),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/sessions/{sessionId}",
            patch(patch_coordinator_chat_session).delete(delete_coordinator_chat_session),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/sessions/{sessionId}/activate",
            post(post_activate_coordinator_chat_session),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/sessions/{sessionId}/revert",
            post(post_coordinator_chat_session_revert),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/sessions/{sessionId}/fork",
            post(post_coordinator_chat_session_fork),
        )
        .route(
            "/api/projects/{id}/coordinator-chat/turns/{turnId}/retry",
            post(retry_coordinator_turn),
        )
        .route(
            "/api/projects/{id}/agents",
            get(list_agents).post(create_agent),
        )
        .route(
            "/api/projects/{id}/agents/sync",
            post(sync_agent_files),
        )
        .route(
            "/api/projects/{id}/agents/from-opencode",
            post(import_opencode_agent),
        )
        .route(
            "/api/projects/{id}/agents/{agentId}/clone",
            post(clone_agent),
        )
        .route(
            "/api/projects/{id}/agents/{agentId}",
            patch(patch_agent).delete(delete_agent),
        )
        .route("/api/cards", post(create_card))
        .route(
            "/api/cards/{id}",
            get(get_card).patch(patch_card).delete(delete_card),
        )
        .route(
            "/api/cards/{id}/checklist/toggle",
            post(toggle_card_checklist),
        )
        .route(
            "/api/cards/{id}/toggle-checklist-item",
            post(toggle_card_checklist),
        )
        .route("/api/cards/{id}/approve", post(approve_card))
        .route("/api/cards/{id}/landing-choice", post(landing_choice_card))
        .route(
            "/api/cards/{id}/comments",
            get(list_card_comments).post(create_card_comment),
        )
        .route(
            "/api/cards/{id}/comments/{commentId}",
            delete(delete_card_comment),
        )
        .route(
            "/api/cards/{id}/comments/{commentId}/send-to-agent",
            post(send_card_comment_to_agent),
        )
        .route(
            "/api/cards/{id}/attachments",
            get(list_card_attachments).post(upload_attachment),
        )
        .route(
            "/api/cards/{id}/attachments/{attachmentId}",
            get(get_card_attachment).delete(delete_card_attachment),
        )
        .route(
            "/api/cards/{id}/request-changes",
            post(request_changes_card),
        )
        .route("/api/cards/{id}/retry", post(retry_card))
        .route("/api/cards/{id}/interrupt", post(interrupt_card))
        .route("/api/coordinator/tick", post(coordinator_tick_handler))
        .route("/api/coordinator/status", get(coordinator_status))
        .route("/api/cards/{id}/messages", get(get_card_messages))
        .route(
            "/api/cards/{id}/sessions/{sessionID}/messages",
            get(get_card_child_session_messages),
        )
        .route(
            "/api/session/{sessionID}/messages",
            get(get_session_messages_by_id),
        )
        .route(
            "/api/cards/{id}/session-permissions",
            get(get_card_session_permissions),
        )
        .route(
            "/api/cards/{id}/session-prompt",
            post(post_card_session_prompt),
        )
        .route(
            "/api/cards/{id}/session-command",
            post(post_card_session_command),
        )
        .route(
            "/api/cards/{id}/session-revert",
            post(post_card_session_revert),
        )
        .route("/api/cards/{id}/session-fork", post(post_card_session_fork))
        .route(
            "/api/cards/{id}/session-interrupt",
            post(interrupt_card_session),
        )
        .route(
            "/api/cards/{id}/session-generate",
            get(post_card_session_generate).post(post_card_session_generate),
        )
        .route(
            "/api/session/{id}/generate",
            post(post_session_generate_passthrough),
        )
        .route(
            "/api/sessions/{id}/generate",
            post(post_session_generate_passthrough),
        )
        .route(
            "/api/sessions/{id}/session-generate",
            post(post_session_generate_passthrough),
        )
        .route("/api/cards/{id}/generate", post(post_card_session_generate))
        .route(
            "/api/cards/{id}/generate-task",
            post(post_card_session_generate),
        )
        .route(
            "/api/cards/{id}/generate-task-from-session",
            post(post_card_session_generate),
        )
        .route(
            "/api/cards/{id}/summarize-session",
            post(post_card_session_generate),
        )
        .route(
            "/api/cards/{id}/session-summary",
            post(post_card_session_generate),
        )
        .route(
            "/api/cards/{id}/create-task-from-session",
            post(post_card_create_task_from_session),
        )
        .route(
            "/api/cards/{id}/create-from-session",
            post(post_card_create_task_from_session),
        )
        .route("/api/cards/{id}/session-diff", get(get_card_session_diff))
        .route("/api/cards/{id}/session-info", get(get_card_session_info))
        .route("/api/sessions/{sessionID}/info", get(get_session_info))
        .route("/api/opencode/permissions", get(list_opencode_permissions))
        .route(
            "/api/opencode/permissions/{sessionID}/{requestID}/reply",
            post(reply_opencode_permission),
        )
        .route("/api/opencode/questions", get(list_opencode_questions))
        .route(
            "/api/opencode/questions/{sessionID}/{requestID}/reply",
            post(reply_opencode_question),
        )
        .route("/api/opencode/forms", get(list_opencode_questions))
        .route(
            "/api/opencode/forms/{sessionID}/{requestID}/reply",
            post(reply_opencode_question),
        )
        // Image uploads (base64) can exceed axum's 2 MiB default body limit;
        // the attachment handler itself enforces the tighter 10 MiB cap.
        .layer(DefaultBodyLimit::max(ATTACHMENT_BODY_LIMIT_BYTES))
        .with_state(state))
}

#[cfg(test)]
mod create_task_from_session_tests {
    use super::*;

    #[test]
    fn parses_json_title_and_markdown_description() {
        let task = parse_generated_task_text(
            "{\"title\":\"Fix parser\",\"description\":\"## Summary\\n\\nHandle empty input\"}",
            "fallback",
        );
        assert_eq!(task.title, "Fix parser");
        assert!(task.description.contains("Handle empty input"));
    }

    #[test]
    fn parses_fenced_json_and_labelled_and_heading_forms() {
        let fenced = parse_generated_task_text(
            "```json\n{\"title\":\"Fenced\",\"description\":\"Body\"}\n```",
            "fallback",
        );
        assert_eq!(fenced.title, "Fenced");
        assert_eq!(fenced.description, "Body");

        let labelled = parse_generated_task_text(
            "Title: Labelled title\n\nDescription:\nMarkdown body here",
            "fallback",
        );
        assert_eq!(labelled.title, "Labelled title");
        assert!(labelled.description.contains("Markdown body here"));

        let heading = parse_generated_task_text(
            "# Heading title\n\n## Summary\n\nHeading body",
            "fallback",
        );
        assert_eq!(heading.title, "Heading title");
        assert!(heading.description.contains("Heading body"));
    }

    #[test]
    fn extracts_text_from_real_generate_shape() {
        let value = json!({"data": {"text": "{\"title\":\"T\",\"description\":\"D\"}", "tokens": {}, "cost": 0}});
        assert_eq!(
            extract_generate_text(&value),
            "{\"title\":\"T\",\"description\":\"D\"}"
        );
        let task = parse_generated_task_text(&extract_generate_text(&value), "fallback");
        assert_eq!(task.title, "T");
        assert_eq!(task.description, "D");
    }
}

#[cfg(test)]
mod landing_instructions_tests {
    use super::*;

    #[test]
    fn parses_the_canonical_structured_section() {
        let content = "# P\n\n## Landing\n- strategy: squash\n\
            - test-command: cargo test --test landing\n\
            - test-command: `cargo clippy`\n\
            - conflict-policy: union for additive CSS\n\n## Other\n- strategy: merge\n";
        let parsed = parse_landing_instructions(content, "AGENTS.md").expect("valid section");
        assert_eq!(parsed.strategy, LandingStrategy::Squash);
        assert_eq!(
            parsed.test_commands,
            ["cargo test --test landing", "cargo clippy"]
        );
        assert_eq!(
            parsed.conflict_policy.as_deref(),
            Some("union for additive CSS")
        );
    }

    #[test]
    fn defaults_to_merge_when_only_test_commands_are_listed() {
        let parsed =
            parse_landing_instructions("## Landing / approval\ntest-command: make test\n", "A.md")
                .expect("test-command only is unambiguous");
        assert_eq!(parsed.strategy, LandingStrategy::Merge);
        assert_eq!(parsed.test_commands, ["make test"]);
    }

    #[test]
    fn missing_section_and_empty_or_prose_only_sections_are_rejected() {
        let missing = parse_landing_instructions("# P\n\n## Build\n- strategy: merge\n", "A.md")
            .expect_err("no landing heading");
        assert!(missing.contains("no landing section"), "{missing}");

        let prose_only = parse_landing_instructions("## Landing\nLanding is automatic.\n", "A.md")
            .expect_err("prose only");
        assert!(prose_only.contains("ambiguous"), "{prose_only}");

        let empty_command = parse_landing_instructions("## Landing\n- test-command: \n", "A.md")
            .expect_err("empty test-command");
        assert!(empty_command.contains("ambiguous"), "{empty_command}");

        let unknown = parse_landing_instructions(
            "## Landing\n- strategy: rebase-onto-main\n- test-command: true\n",
            "A.md",
        )
        .expect_err("unknown strategy");
        assert!(unknown.contains("ambiguous"), "{unknown}");
    }

    #[test]
    fn keys_inside_code_fences_are_not_executed_instructions() {
        let content = "## Landing\n- strategy: merge\n- test-command: true\n\n\
            ```markdown\n- strategy: squash\n- test-command: false\n```\n";
        let parsed = parse_landing_instructions(content, "A.md").expect("fenced example ignored");
        assert_eq!(parsed.strategy, LandingStrategy::Merge);
        assert_eq!(parsed.test_commands, ["true"]);
    }

    #[test]
    fn local_landing_file_parses_without_a_heading_and_accepts_rebase_ff() {
        let parsed = parse_local_landing_instructions(
            "- strategy: rebase-ff\n- test-command: make engine-test\n\
             - conflict-policy: manual on the ticket branch\n\n## Notes\nprose\n",
            ".opencode/landing.md",
        )
        .expect("local file parses whole-document");
        assert_eq!(parsed.strategy, LandingStrategy::RebaseFastForward);
        assert_eq!(parsed.test_commands, ["make engine-test"]);
        assert_eq!(
            parsed.conflict_policy.as_deref(),
            Some("manual on the ticket branch")
        );

        let conflict = parse_local_landing_instructions(
            "- strategy: merge\n- strategy: squash\n",
            ".opencode/landing.md",
        )
        .expect_err("conflicting local strategies");
        assert!(
            conflict.contains("local landing") && conflict.contains("multiple different strategies"),
            "{conflict}"
        );
    }

    #[test]
    fn inference_is_confident_only_for_one_strategy_with_a_test_gate() {
        let sources = vec![(
            PathBuf::from("AGENTS.md"),
            "# P\n\n## Commands\n- Run `make engine-test` before landing.\n\n\
             ## Releasing\nLand by rebase and fast-forward, never a merge commit.\n"
                .to_owned(),
        )];
        let inferred = infer_landing_plan(&sources).expect("modV-style guidance is confident");
        assert_eq!(inferred.strategy, LandingStrategy::RebaseFastForward);
        assert_eq!(inferred.test_commands, ["make engine-test"]);
        assert_eq!(inferred.origin, LandingOrigin::Inferred);
        assert!(
            inferred.evidence.iter().any(|e| e.contains("fast-forward")),
            "evidence should quote the releasing line: {:?}",
            inferred.evidence
        );

        let conflicting = vec![(
            PathBuf::from("AGENTS.md"),
            "Run `make test`.\nLand with a merge commit.\nSome teams land with a squash.\n"
                .to_owned(),
        )];
        let (why, _evidence) = infer_landing_plan(&conflicting).expect_err("conflict must ask");
        assert!(why.contains("conflicting"), "{why}");

        let no_test = vec![(
            PathBuf::from("AGENTS.md"),
            "Land with a merge commit after approval.\n".to_owned(),
        )];
        let (why, _evidence) = infer_landing_plan(&no_test).expect_err("no test gate must ask");
        assert!(why.contains("no discernible test command"), "{why}");
    }

    #[test]
    fn inference_ignores_modv_false_positive_merge_lines_and_infers_rebase_ff() {
        // The MODV-4 fixture: modV's real guidance lines that used to
        // false-fire a Merge signal — docs/releasing.md's semver note
        // ("Merge commits are ignored."), the generic verb in
        // "Preferred: merge to main a commit whose subject is..." and
        // .opencode/memory.md's "git merge --ff-only <feature>" step.
        // The only explicit strategy phrasing is rebase+fast-forward
        // ("never merge-commit"), so inference must be confident
        // rebase-ff, not Err(conflicting merge/rebase-ff).
        let sources = vec![
            (
                PathBuf::from("AGENTS.md"),
                "# modV\n\n## Commands\n- `cargo test` — full suite.\n\n\
                 ## Releasing\n\
                 Releases are cut by conventional commits on `main` via `tools/semver-next.sh`: \
                 Merge commits are ignored.\n\
                 Preferred: merge to main a commit whose subject is `feat: ...`.\n"
                    .to_owned(),
            ),
            (
                PathBuf::from("docs/releasing.md"),
                "# Releasing\n\nMerge commits are ignored by the semver tool.\n".to_owned(),
            ),
            (
                PathBuf::from(".opencode/memory.md"),
                "- **Rebase and fast-forward, never merge-commit into `main`.**\n\n\
                 Commit on a feature branch, rebase, then `git merge --ff-only <feature>` \
                 and `git push origin <feature>:main` (must be a fast-forward).\n"
                    .to_owned(),
            ),
        ];
        let inferred = infer_landing_plan(&sources)
            .expect("modV guidance must infer rebase-ff confidently (_merge false positives ignored_)");
        assert_eq!(inferred.strategy, LandingStrategy::RebaseFastForward);
        assert!(
            inferred.test_commands.iter().any(|c| c.contains("cargo test")),
            "test gate should be picked up: {:?}",
            inferred.test_commands
        );
    }

    #[test]
    fn inference_ignored_and_ff_only_merges_do_not_register_merge_but_merge_commit_does() {
        // "Merge commits are ignored." (semver context) must not
        // register Merge; "git merge --ff-only" maps to the
        // rebase-ff (fast-forward) family, not Merge.
        let ignored = vec![(
            PathBuf::from("AGENTS.md"),
            "Run `make test` before landing.\n\
             Merge commits are ignored.\n\
             Land by rebase and fast-forward.\n"
                .to_owned(),
        )];
        let inferred = infer_landing_plan(&ignored)
            .expect("ignored merge commits must not conflict with rebase+ff");
        assert_eq!(inferred.strategy, LandingStrategy::RebaseFastForward);

        let ff_only = vec![(
            PathBuf::from(".opencode/memory.md"),
            "- Run `make test` before landing.\n\
             - Land with `git merge --ff-only <feature>` (a fast-forward).\n"
                .to_owned(),
        )];
        let inferred = infer_landing_plan(&ff_only)
            .expect("git merge --ff-only must not register a Merge strategy");
        assert_eq!(inferred.strategy, LandingStrategy::RebaseFastForward);

        // An explicit "merge commit" strategy statement still does.
        let merge_commit = vec![(
            PathBuf::from("AGENTS.md"),
            "Run `make test` before landing.\nLand with a merge commit after approval.\n"
                .to_owned(),
        )];
        let inferred = infer_landing_plan(&merge_commit).expect("merge commit strategy infers");
        assert_eq!(inferred.strategy, LandingStrategy::Merge);
    }

    #[test]
    fn rendered_local_landing_round_trips_through_the_local_parser() {
        let instr = LandingInstructions {
            source_path: "AGENTS.md".to_owned(),
            strategy: LandingStrategy::RebaseFastForward,
            test_commands: vec!["make engine-test".to_owned()],
            conflict_policy: None,
            require_clean_worktree: true,
            require_commits_ahead: true,
            origin: LandingOrigin::Inferred,
            evidence: vec!["AGENTS.md: Land by rebase and fast-forward".to_owned()],
        };
        let rendered = render_local_landing(&instr, "test provenance");
        let parsed = parse_local_landing_instructions(&rendered, ".opencode/landing.md")
            .expect("rendered local file parses");
        assert_eq!(parsed.strategy, LandingStrategy::RebaseFastForward);
        assert_eq!(parsed.test_commands, ["make engine-test"]);
    }

    #[test]
    fn project_settings_default_permissive_and_patch_aliases() {
        let defaults = ProjectSettings::default();
        assert_eq!(defaults.ticket_start.worktree, "opencode");
        assert_eq!(defaults.ticket_start.branch, "none");
        assert_eq!(defaults.ticket_start.prompt, "none");
        assert_eq!(defaults.ticket_start.auto_finalize, "none");
        assert!(defaults.landing.strategy.is_none());
        assert!(defaults.landing.require_clean_worktree);
        assert!(defaults.landing.require_commits_ahead);
        assert_eq!(defaults.landing.pre_landing_command, "");
        assert!(!defaults.landing.is_plan_configured());

        let updated = apply_project_settings_patch(
            &defaults,
            &json!({
                "ticket_start": {
                    "worktree_mode": "git-worktree",
                    "create_branch": true,
                    "branch_name": "feature/{card_id8}",
                    "prompt_commit": true,
                    "auto_commit": true,
                    "commit_message": "custom {card_id8}"
                },
                "landing": {
                    "landing_strategy": "squash",
                    "test_command": "make test",
                    "conflict_policy": "union",
                    "allow_dirty": true,
                    "allow_no_commits": true,
                    "pre_landing_command": "git pull --ff-only\necho prep"
                }
            }),
        )
        .expect("aliases normalize");
        assert_eq!(updated.ticket_start.worktree, "opencode");
        assert_eq!(updated.ticket_start.branch, "ticket");
        assert_eq!(
            updated.ticket_start.resolve_branch("abcd1234-rest"),
            "feature/abcd1234"
        );
        assert!(updated.ticket_start.prompt_commit());
        assert!(updated.ticket_start.auto_finalize_commit());
        assert_eq!(
            updated.ticket_start.resolve_commit_message("abcd1234-rest"),
            "custom abcd1234"
        );
        assert_eq!(updated.landing.strategy, Some(LandingStrategy::Squash));
        assert_eq!(updated.landing.test_commands, ["make test"]);
        assert_eq!(updated.landing.conflict_policy.as_deref(), Some("union"));
        assert!(updated.landing.is_plan_configured());
        assert!(!updated.landing.require_clean_worktree);
        assert!(!updated.landing.require_commits_ahead);
        assert_eq!(
            updated.landing.pre_landing_command,
            "git pull --ff-only\necho prep"
        );

        let merged = apply_project_settings_patch(
            &updated,
            &json!({"landing": {"test_commands": ["cargo test", "cargo test"]}}),
        )
        .expect("partial patch preserves other fields");
        assert_eq!(merged.landing.strategy, Some(LandingStrategy::Squash));
        assert_eq!(merged.landing.test_commands, ["cargo test"]);
        assert_eq!(
            merged.landing.pre_landing_command,
            "git pull --ff-only\necho prep",
            "partial patch preserves the hook"
        );
        assert_eq!(merged.ticket_start.branch, "ticket");

        // A hook alone is approval prep, not a landing plan: file
        // discovery must still supply the strategy/test gate.
        let hook_only = apply_project_settings_patch(
            &defaults,
            &json!({"landing": {"pre_landing_command": "git pull --ff-only"}}),
        )
        .expect("hook-only settings");
        assert!(!hook_only.landing.is_plan_configured());

        let reset = apply_project_settings_patch(&updated, &json!({"landing": null}))
            .expect("null resets landing section");
        assert!(reset.landing.strategy.is_none());
        assert_eq!(reset.landing.pre_landing_command, "");
        assert_eq!(reset.ticket_start.branch, "ticket");
    }

    #[test]
    fn ticket_start_pre_worktree_command_defaults_patches_and_validates() {
        let defaults = ProjectSettings::default();
        let default_start = defaults.ticket_start.to_api_json();
        assert!(
            default_start.as_object().unwrap().contains_key("pre_worktree_command"),
            "default ticket_start API JSON must contain pre_worktree_command key: {default_start}"
        );
        assert_eq!(
            default_start["pre_worktree_command"],
            json!(null),
            "default ticket_start.pre_worktree_command must be null/unset: {default_start}"
        );
        let storage = defaults.ticket_start.to_storage_json();
        assert!(
            storage.as_object().unwrap().contains_key("pre_worktree_command"),
            "default storage JSON must contain pre_worktree_command key: {storage}"
        );
        assert_eq!(
            storage["pre_worktree_command"],
            json!(null),
            "default storage JSON must expose pre_worktree_command as null"
        );

        let updated = apply_project_settings_patch(
            &defaults,
            &json!({
                "ticket_start": {
                    "pre_worktree_command": "  echo hello\nnpm install  "
                }
            }),
        )
        .expect("pre_worktree_command string should be accepted");
        let start = updated.ticket_start.to_api_json();
        assert_eq!(
            start["pre_worktree_command"],
            json!("echo hello\nnpm install"),
            "pre_worktree_command must be stored trimmed (multiline preserved): {start}"
        );
        assert_eq!(updated.ticket_start.branch, "none", "other ticket_start fields preserved");
        assert!(
            ticket_start_is_configured(&updated.ticket_start),
            "setting pre_worktree_command alone should mark ticket_start configured"
        );

        let cleared_empty = apply_project_settings_patch(
            &updated,
            &json!({"ticket_start": {"pre_worktree_command": "   "}}),
        )
        .expect("whitespace-only pre_worktree_command clears");
        assert_eq!(
            cleared_empty.ticket_start.to_api_json()["pre_worktree_command"],
            json!(null),
            "whitespace-only must clear to null"
        );

        let cleared_null = apply_project_settings_patch(
            &updated,
            &json!({"ticket_start": {"pre_worktree_command": null}}),
        )
        .expect("null pre_worktree_command clears");
        assert_eq!(
            cleared_null.ticket_start.to_api_json()["pre_worktree_command"],
            json!(null),
            "null must clear to null"
        );

        let merged = apply_project_settings_patch(
            &updated,
            &json!({"ticket_start": {"branch": "ticket"}}),
        )
        .expect("partial patch preserves pre_worktree_command");
        assert_eq!(merged.ticket_start.to_api_json()["pre_worktree_command"], json!("echo hello\nnpm install"));
        assert_eq!(merged.ticket_start.branch, "ticket");

        let reset_section = apply_project_settings_patch(&updated, &json!({"ticket_start": null}))
            .expect("ticket_start null resets section");
        assert_eq!(
            reset_section.ticket_start.to_api_json()["pre_worktree_command"],
            json!(null),
            "ticket_start null reset must clear pre_worktree_command"
        );

        let reset_list = apply_project_settings_patch(
            &updated,
            &json!({"reset": ["ticket_start"]}),
        )
        .expect("reset list resets ticket_start");
        assert_eq!(
            reset_list.ticket_start.to_api_json()["pre_worktree_command"],
            json!(null),
            "reset [ticket_start] must clear pre_worktree_command"
        );

        let inline = apply_project_settings_patch(
            &defaults,
            &json!({"pre_worktree_command": "echo inline"}),
        )
        .expect("inline top-level pre_worktree_command should be accepted");
        assert_eq!(
            inline.ticket_start.to_api_json()["pre_worktree_command"],
            json!("echo inline"),
            "inline top-level patch must set pre_worktree_command"
        );

        for bad in [json!(42), json!(true), json!(["echo hi"]), json!({"cmd": "echo hi"})] {
            let err = apply_project_settings_patch(
                &defaults,
                &json!({"ticket_start": {"pre_worktree_command": bad}}),
            )
            .expect_err("non-string pre_worktree_command must be rejected");
            assert!(
                err.contains("pre_worktree_command"),
                "validation error should mention pre_worktree_command, got: {err}"
            );
        }
    }

    #[test]
    fn invalid_project_settings_values_are_rejected() {
        let defaults = ProjectSettings::default();
        let bad_strategy = apply_project_settings_patch(
            &defaults,
            &json!({"landing": {"strategy": "bogus"}}),
        )
        .expect_err("unknown strategy");
        assert!(bad_strategy.contains("landing strategy"), "{bad_strategy}");
        let bad_branch = apply_project_settings_patch(
            &defaults,
            &json!({"ticket_start": {"branch": "weird"}}),
        )
        .expect_err("unknown branch");
        assert!(bad_branch.contains("branch"), "{bad_branch}");
        let bad_hook = apply_project_settings_patch(
            &defaults,
            &json!({"landing": {"pre_landing_command": 123}}),
        )
        .expect_err("numeric pre_landing_command");
        assert!(
            bad_hook.contains("pre_landing_command"),
            "{bad_hook}"
        );
    }

    #[test]
    fn pre_landing_output_tail_keeps_the_end() {
        assert_eq!(output_tail("short", 2000), "short");
        let long = "a".repeat(50) + &"b".repeat(50);
        let tail = output_tail(&long, 10);
        assert_eq!(tail, "b".repeat(10));
    }

    #[test]
    fn pre_landing_command_times_out() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let outcome = runtime
            .block_on(run_pre_landing_command(
                ".",
                "sleep 5",
                std::time::Duration::from_millis(50),
            ))
            .expect("hook runs");
        assert!(outcome.timed_out, "status: {}", outcome.status);
        assert!(!outcome.success);
        assert!(outcome.status.contains("timed out"), "{}", outcome.status);
    }

    #[test]
    fn this_repos_agents_md_parses_as_merge_with_cargo_test() {
        // The canonical example must stay parseable: board approval
        // landing this very project reads §11 of this file.
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("AGENTS.md");
        let content = std::fs::read_to_string(&path).expect("AGENTS.md readable");
        let parsed = parse_landing_instructions(&content, &path.display().to_string())
            .expect("this repo's AGENTS.md landing section parses");
        assert_eq!(parsed.strategy, LandingStrategy::Merge);
        assert_eq!(parsed.test_commands, ["cargo test"]);
        assert!(
            parsed
                .conflict_policy
                .as_deref()
                .is_some_and(|policy| policy.contains("union")),
            "conflict policy should mention union resolution: {:?}",
            parsed.conflict_policy
        );
    }
}

#[cfg(test)]
mod stream_event_tests {
    use super::*;

    #[test]
    fn inbox_events_are_relayed_as_session_events() {
        // The UI depends on `session.inbox.*` reaching the board WS: it
        // carries no transcript part, so the normalizer must still emit a
        // session event (the frontend refreshes the proxied inbox from it).
        let mut normalizer = StreamEventNormalizer::new();
        let relayed = normalizer
            .observe(&json!({
                "type": "session.inbox.enqueued",
                "properties": {
                    "sessionID": "ses_inbox",
                    "itemID": "inbox_1",
                    "message": { "text": "queued hello" },
                },
            }))
            .expect("inbox event should be relayed");
        assert_eq!(relayed["type"], "session_event");
        assert_eq!(relayed["event_type"], "session.inbox.enqueued");
        assert_eq!(relayed["session_id"], "ses_inbox");
        assert_eq!(relayed["seq"], 1);
    }
}
