//! Read-only conversation history for the local Studio adapter.
//!
//! Meka's `GET /v1/sessions/{id}/history` is what a client opens a session with: everything
//! said, oldest first, paged by a position that is never reused. Misakas does not keep a second
//! transcript. Codex owns the conversation, in the rollout it appends under
//! `$CODEX_HOME/sessions` for the thread named by the session's `codex-thread` file, so that file
//! is what this module serves.
//!
//! A thread can inherit turns from the thread it was forked from. Codex records that base in the
//! rollout's `session_meta` (`history_base`), and Misakas records its own revision branch in
//! `branch.json`; both are followed before the thread's own turns, with the inherited part cut
//! where the fork was made. That keeps a revised chat's earlier turns visible without showing
//! turns the source conversation wrote after the branch point.
//!
//! Only what Codex actually recorded is served. Developer instructions and the environment
//! context Codex stores beside a prompt are not something a person wrote, so they are never
//! turned into prompts. Reasoning, compaction bookkeeping and item kinds this adapter does not
//! understand are skipped rather than reconstructed: the history shows what was said, not a
//! speculative account of it. Tool calls and their outputs are carried as `tool_use` and
//! `tool_result` blocks, which Studio pairs by id, so the calls that produced the conversation
//! remain inspectable after a reload.
//!
//! Positions are assigned in file order from 1. `before` and `after` are exclusive, as Meka's
//! are; a page names the next position in the direction it was read. The response's `ETag` is
//! the conversation's last position.

use crate::{chat::Branch, sessions::Sessions};
use anyhow::{Result, bail};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::{Path as FsPath, PathBuf},
};

/// The page Meka serves when the client does not ask for one.
const DEFAULT_LIMIT: usize = 200;
/// The largest page Meka serves; a smaller request is honoured, a larger one is clamped.
const MAX_LIMIT: usize = 1000;
/// A revision chain is short; this only keeps a corrupt `branch.json` or `history_base` from
/// walking forever.
const MAX_DEPTH: usize = 16;

const HISTORY: &str = "/meka/v1/sessions/{id}/history";

#[derive(Deserialize)]
struct HistoryQuery {
    /// The page below this position: the `next_before` of the page above it.
    before: Option<i64>,
    /// The page above this position: the `next_after` of the page below it.
    after: Option<i64>,
    /// How many entries at most, 200 by default, clamped to 1..1000. Read as a signed number
    /// so a negative limit is clamped, as Meka clamps it, rather than refused by extraction.
    limit: Option<i64>,
}

#[derive(Serialize)]
struct HistoryResponse {
    session_id: String,
    position: u64,
    items: Vec<HistoryItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_before: Option<u64>,
}

/// The only kind of entry Codex history yields here: a message someone or the agent said.
#[derive(Serialize)]
struct HistoryItem {
    #[serde(rename = "type")]
    kind: &'static str,
    position: u64,
    created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_id: Option<String>,
    role: &'static str,
    content: Vec<Block>,
}

#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: Vec<ToolContent>,
        is_error: bool,
    },
    /// An image a prompt carried. The rollout names the file or carries the bytes, but this
    /// adapter has no blob store to serve them from, so `hash` is absent and Studio says the
    /// bytes are unavailable rather than the attachment disappearing from the history.
    Image {
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
        media_type: String,
    },
}

#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolContent {
    Text { text: String },
}

/// One message before its position is assigned.
#[derive(Clone)]
struct Entry {
    created_at: String,
    turn_id: Option<String>,
    role: &'static str,
    content: Vec<Block>,
}

impl Entry {
    fn user(created_at: String, turn_id: Option<String>, content: Vec<Block>) -> Self {
        Self {
            created_at,
            turn_id,
            role: "user",
            content,
        }
    }

    fn assistant(created_at: String, turn_id: Option<String>, content: Vec<Block>) -> Self {
        Self {
            created_at,
            turn_id,
            role: "assistant",
            content,
        }
    }

    fn tool_use(
        created_at: String,
        turn_id: Option<String>,
        id: String,
        name: String,
        input: Value,
    ) -> Self {
        Self::assistant(
            created_at,
            turn_id,
            vec![Block::ToolUse { id, name, input }],
        )
    }

    fn tool_result(
        created_at: String,
        turn_id: Option<String>,
        tool_use_id: String,
        text: String,
        is_error: bool,
    ) -> Self {
        let content = (!text.is_empty())
            .then(|| vec![ToolContent::Text { text }])
            .unwrap_or_default();
        Self::user(
            created_at,
            turn_id,
            vec![Block::ToolResult {
                tool_use_id,
                content,
                is_error,
            }],
        )
    }
}

#[derive(Debug)]
struct Problem {
    status: StatusCode,
    kind: &'static str,
    title: &'static str,
    detail: String,
}

impl Problem {
    fn not_found(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            kind: "not-found",
            title: "Not found",
            detail: detail.into(),
        }
    }

    fn internal() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            kind: "internal",
            title: "Internal error",
            detail: "Misakas could not read this session's history.".to_owned(),
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let body = json!({
            "type": format!("urn:meka-studio:{}", self.kind),
            "title": self.title,
            "status": self.status.as_u16(),
            "detail": self.detail,
        });
        let mut response = (self.status, Json(body)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

pub fn routes() -> Router<Sessions> {
    Router::new().route(HISTORY, get(history))
}

async fn history(
    State(sessions): State<Sessions>,
    Path(id): Path<u64>,
    Query(query): Query<HistoryQuery>,
) -> Result<Response, Problem> {
    let dir = sessions.submission(id).map(|(dir, _)| dir);
    let codex_home = crate::codex::codex_home();
    tokio::task::spawn_blocking(move || respond(dir.as_deref(), codex_home.as_deref(), id, query))
        .await
        .map_err(|_| Problem::internal())?
}

fn respond(
    dir: Option<&FsPath>,
    codex_home: Option<&FsPath>,
    session: u64,
    query: HistoryQuery,
) -> Result<Response, Problem> {
    let dir = dir.ok_or_else(|| Problem::not_found(format!("Unknown session {session}.")))?;
    let entries = collect_session(dir, codex_home, 0).map_err(|error| {
        eprintln!("Reading history for session {session}: {error:#}");
        Problem::internal()
    })?;
    let position = entries.len() as u64;
    let body = page(&entries, &query, session.to_string());
    let etag =
        HeaderValue::from_str(&format!("\"{position}\"")).map_err(|_| Problem::internal())?;
    let mut response = Json(body).into_response();
    response.headers_mut().insert(header::ETAG, etag);
    Ok(response)
}

/// The page of `entries` the query names, with the positions that lead to its neighbours.
fn page(entries: &[Entry], query: &HistoryQuery, session_id: String) -> HistoryResponse {
    let limit = query
        .limit
        .unwrap_or(DEFAULT_LIMIT as i64)
        .clamp(1, MAX_LIMIT as i64) as usize;
    // Meka reads `after` when both are present.
    let (start, end, next_after, next_before) = if let Some(after) = query.after {
        // A position before the first row names the whole conversation; no row has a
        // negative position.
        let start = usize::try_from(after.max(0))
            .unwrap_or(usize::MAX)
            .min(entries.len());
        let end = start.saturating_add(limit).min(entries.len());
        let next_after = (end < entries.len()).then_some(end as u64);
        (start, end, next_after, None)
    } else {
        let end = query
            .before
            .map(|before| {
                if before <= 0 {
                    0
                } else {
                    usize::try_from(before - 1)
                        .unwrap_or(usize::MAX)
                        .min(entries.len())
                }
            })
            .unwrap_or(entries.len());
        let start = end.saturating_sub(limit);
        let next_before = (start > 0).then_some((start + 1) as u64);
        (start, end, None, next_before)
    };
    let items = entries[start..end]
        .iter()
        .enumerate()
        .map(|(offset, entry)| HistoryItem {
            kind: "message",
            position: (start + offset + 1) as u64,
            created_at: entry.created_at.clone(),
            turn_id: entry.turn_id.clone(),
            role: entry.role,
            content: entry.content.clone(),
        })
        .collect();
    HistoryResponse {
        session_id,
        position: entries.len() as u64,
        items,
        next_after,
        next_before,
    }
}

/// The session's thread, the turns it inherited, and its own turns, in that order.
fn collect_session(dir: &FsPath, codex_home: Option<&FsPath>, depth: usize) -> Result<Vec<Entry>> {
    if depth > MAX_DEPTH {
        bail!("session history is branched too deeply");
    }
    let thread = read_thread_id(dir);
    let rollout = thread
        .as_deref()
        .and_then(|thread| rollout_path(codex_home, thread));
    let base = match rollout.as_deref() {
        Some(path) => match history_base(path) {
            Ok(base) => base,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        },
        None => None,
    };
    let mut entries = Vec::new();
    if let Some(base) = base {
        // Codex writes the base in the new thread's metadata; the parent's own rollout is the
        // source, cut at the ordinal the fork copied.
        entries.extend(collect_thread(
            &base.thread_id,
            codex_home,
            Some(base.end_ordinal_exclusive),
            depth + 1,
        )?);
    } else if let Some(branch) = read_branch(dir) {
        let mut inherited = collect_session(&branch.source, codex_home, depth + 1)?;
        truncate_through(&mut inherited, &branch.through);
        entries.extend(inherited);
    }
    if let Some(rollout) = rollout {
        entries.extend(parse_rollout(&rollout, None)?);
    }
    Ok(entries)
}

/// A thread's rollout plus whatever that thread inherited, for a `history_base` parent.
fn collect_thread(
    thread: &str,
    codex_home: Option<&FsPath>,
    ordinal_limit: Option<u64>,
    depth: usize,
) -> Result<Vec<Entry>> {
    if depth > MAX_DEPTH {
        bail!("session history is branched too deeply");
    }
    let Some(path) = rollout_path(codex_home, thread) else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    if let Some(base) = history_base(&path)? {
        entries.extend(collect_thread(
            &base.thread_id,
            codex_home,
            Some(base.end_ordinal_exclusive),
            depth + 1,
        )?);
    }
    entries.extend(parse_rollout(&path, ordinal_limit)?);
    Ok(entries)
}

fn rollout_path(codex_home: Option<&FsPath>, thread: &str) -> Option<PathBuf> {
    codex_home.and_then(|home| crate::codex::rollout_path_in(home, thread))
}

#[derive(Deserialize)]
struct HistoryBase {
    thread_id: String,
    /// The parent's rollout ordinal the fork copied up to, exclusive.
    end_ordinal_exclusive: u64,
}

/// The fork point Codex records in a rollout's first line, when it has one.
fn history_base(path: &FsPath) -> std::io::Result<Option<HistoryBase>> {
    let mut line = String::new();
    BufReader::new(File::open(path)?).read_line(&mut line)?;
    let Ok(record) = serde_json::from_str::<Value>(&line) else {
        return Ok(None);
    };
    if record["type"] != "session_meta" {
        return Ok(None);
    }
    Ok(serde_json::from_value::<HistoryBase>(record["payload"]["history_base"].clone()).ok())
}

/// The session's own thread id, as `codex.rs` writes it once the thread exists.
fn read_thread_id(dir: &FsPath) -> Option<String> {
    let id = std::fs::read_to_string(dir.join("codex-thread")).ok()?;
    let id = id.trim();
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then(|| id.to_owned())
}

/// Misakas's own revision branch, for threads Codex did not record a `history_base` for.
fn read_branch(dir: &FsPath) -> Option<Branch> {
    let data = std::fs::read(dir.join("branch.json")).ok()?;
    let branch: Branch = serde_json::from_slice(&data).ok()?;
    let source = std::fs::canonicalize(&branch.source).ok()?;
    source.is_dir().then_some(Branch {
        source,
        through: branch.through,
    })
}

/// Keeps the source conversation only through the turn revised from, dropping every later turn.
fn truncate_through(entries: &mut Vec<Entry>, through: &str) {
    match entries
        .iter()
        .rposition(|entry| entry.turn_id.as_deref() == Some(through))
    {
        Some(index) => entries.truncate(index + 1),
        None => {
            if !entries.is_empty() {
                eprintln!(
                    "Revision source does not hold turn {through}; dropping inherited history"
                );
                entries.clear();
            }
        }
    }
}

/// Reads a rollout line by line. A line still being written, or one this build cannot parse, is
/// skipped; history written before an item-completed stream began is read from the older events.
fn parse_rollout(path: &FsPath, ordinal_limit: Option<u64>) -> Result<Vec<Entry>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut entries = Vec::new();
    let mut modern = false;
    let mut turn = None;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let Ok(read) = reader.read_until(b'\n', &mut line) else {
            break;
        };
        if read == 0 {
            break;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if let (Some(limit), Some(ordinal)) = (ordinal_limit, record["ordinal"].as_u64())
            && ordinal >= limit
        {
            break;
        }
        if record["type"] != "event_msg" {
            continue;
        }
        let Some(created_at) = record["timestamp"].as_str() else {
            continue;
        };
        let payload = &record["payload"];
        let kind = payload["type"].as_str().unwrap_or_default();
        if kind == "task_started" {
            if let Some(id) = payload["turn_id"].as_str() {
                turn = Some(id.to_owned());
            }
            continue;
        }
        if kind == "item_completed" {
            modern = true;
            if let Some(id) = payload["turn_id"].as_str() {
                turn = Some(id.to_owned());
            }
            push_item(&payload["item"], created_at, &turn, &mut entries);
            continue;
        }
        // Once a rollout carries item-completed events, its older message events describe the
        // same turns; reading both would say everything twice.
        if modern {
            continue;
        }
        match kind {
            "user_message" => {
                let content = payload["message"]
                    .as_str()
                    .filter(|message| !message.is_empty())
                    .map(|text| {
                        vec![Block::Text {
                            text: text.to_owned(),
                        }]
                    })
                    .unwrap_or_default();
                entries.push(Entry::user(created_at.to_owned(), turn.clone(), content));
            }
            "agent_message" => {
                if let Some(text) = payload["message"]
                    .as_str()
                    .filter(|message| !message.is_empty())
                {
                    entries.push(Entry::assistant(
                        created_at.to_owned(),
                        turn.clone(),
                        vec![Block::Text {
                            text: text.to_owned(),
                        }],
                    ));
                }
            }
            "exec_command_end" | "patch_apply_end" | "web_search_end" => {
                let mut item = payload.clone();
                item["type"] = json!(match kind {
                    "exec_command_end" => "CommandExecution",
                    "patch_apply_end" => "FileChange",
                    _ => "Extension",
                });
                if item.get("id").is_none() {
                    item["id"] = payload["call_id"].clone();
                }
                if kind == "web_search_end" {
                    item["kind"] = json!("web.search");
                }
                if item.get("status").is_none() {
                    item["status"] = json!(if payload["success"].as_bool() == Some(false) {
                        "failed"
                    } else {
                        "completed"
                    });
                }
                push_item(&item, created_at, &turn, &mut entries);
            }
            _ => {}
        }
    }
    Ok(entries)
}

/// Turns a Codex thread item into the messages Meka's history types. A tool run becomes the
/// `tool_use`/`tool_result` pair Studio pairs by id; the names are the Meka ones for the same
/// action, so its tool cards keep their summaries and icons.
fn push_item(item: &Value, created_at: &str, turn: &Option<String>, out: &mut Vec<Entry>) {
    let Some(kind) = item["type"].as_str() else {
        return;
    };
    match kind {
        "UserMessage" => {
            out.push(Entry::user(
                created_at.to_owned(),
                turn.clone(),
                user_content(item),
            ));
        }
        "AgentMessage" => {
            if let Some(text) = text_content(item) {
                out.push(Entry::assistant(
                    created_at.to_owned(),
                    turn.clone(),
                    vec![Block::Text { text }],
                ));
            }
        }
        "Plan" => {
            if let Some(text) = item["text"].as_str().filter(|text| !text.is_empty()) {
                out.push(Entry::assistant(
                    created_at.to_owned(),
                    turn.clone(),
                    vec![Block::Text {
                        text: text.to_owned(),
                    }],
                ));
            }
        }
        "CommandExecution" => {
            let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                return;
            };
            let mut input = json!({ "command": command_text(item) });
            if let Some(cwd) = item["cwd"].as_str() {
                input["cwd"] = json!(cwd);
            }
            out.push(Entry::tool_use(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                "shell_execute".to_owned(),
                input,
            ));
            let mut text = item["aggregated_output"]
                .as_str()
                .filter(|output| !output.is_empty())
                .or_else(|| item["formatted_output"].as_str())
                .or_else(|| item["stdout"].as_str())
                .unwrap_or_default()
                .to_owned();
            append(&mut text, item["stderr"].as_str());
            out.push(Entry::tool_result(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                text,
                failed(item),
            ));
        }
        "FileChange" => {
            let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                return;
            };
            let changes = item["changes"].clone();
            if changes.is_null() {
                return;
            }
            let mut input = json!({ "changes": changes });
            if let Some(path) = item["changes"]
                .as_object()
                .and_then(|changes| changes.keys().next())
            {
                input["path"] = json!(path);
            }
            out.push(Entry::tool_use(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                "file_edit".to_owned(),
                input,
            ));
            let mut text = item["stdout"].as_str().unwrap_or_default().to_owned();
            append(&mut text, item["stderr"].as_str());
            out.push(Entry::tool_result(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                text,
                failed(item),
            ));
        }
        "McpToolCall" => {
            let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                return;
            };
            let server = item["server"].as_str().unwrap_or("mcp");
            let tool = item["tool"].as_str().unwrap_or("call");
            out.push(Entry::tool_use(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                format!("mcp__{server}__{tool}"),
                object(item["arguments"].clone()),
            ));
            let mut content = Vec::new();
            if let Some(result) = item.get("result").filter(|value| !value.is_null()) {
                if let Some(parts) = result["content"].as_array() {
                    content.extend(parts.iter().filter_map(|part| {
                        part["text"].as_str().map(|text| ToolContent::Text {
                            text: text.to_owned(),
                        })
                    }));
                }
                if content.is_empty() {
                    let text = value_text(result);
                    if !text.is_empty() {
                        content.push(ToolContent::Text { text });
                    }
                }
            }
            if let Some(error) = item.get("error").filter(|value| !value.is_null()) {
                let text = value_text(error);
                if !text.is_empty() {
                    content.push(ToolContent::Text { text });
                }
            }
            out.push(Entry::user(
                created_at.to_owned(),
                turn.clone(),
                vec![Block::ToolResult {
                    tool_use_id: id.to_owned(),
                    content,
                    is_error: failed(item),
                }],
            ));
        }
        "Extension" => extension(item, created_at, turn, out),
        "ImageView" => {
            let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                return;
            };
            out.push(Entry::tool_use(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                "view_image".to_owned(),
                json!({ "path": item["path"].as_str().unwrap_or_default() }),
            ));
            out.push(Entry::tool_result(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                String::new(),
                false,
            ));
        }
        "CollabAgentToolCall" => {
            let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                return;
            };
            let mut input = json!({});
            for key in ["receiver_thread_ids", "receiver_agents", "model"] {
                if let Some(value) = item.get(key).filter(|value| !value.is_null()) {
                    input[key] = value.clone();
                }
            }
            out.push(Entry::tool_use(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                item["tool"].as_str().unwrap_or("agent").to_owned(),
                input,
            ));
            let text = value_text(&item["agents_states"]);
            out.push(Entry::tool_result(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                text,
                failed(item),
            ));
        }
        _ => {}
    }
}

/// Codex's tool calls outside the command and file families, such as search, image generation
/// and sleep.
fn extension(item: &Value, created_at: &str, turn: &Option<String>, out: &mut Vec<Entry>) {
    let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
        return;
    };
    match item["kind"].as_str().unwrap_or("extension") {
        "web.search" => {
            let mut input = json!({ "query": item["query"].as_str().unwrap_or_default() });
            if let Some(action) = item.get("action").filter(|value| !value.is_null()) {
                input["action"] = action.clone();
            }
            out.push(Entry::tool_use(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                "web_search".to_owned(),
                input,
            ));
            let text = item
                .get("results")
                .filter(|value| !value.is_null())
                .map(value_text)
                .unwrap_or_default();
            out.push(Entry::tool_result(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                text,
                failed(item),
            ));
        }
        "image_gen.generation" => {
            let prompt = item["revisedPrompt"]
                .as_str()
                .or_else(|| item["prompt"].as_str())
                .unwrap_or_default();
            out.push(Entry::tool_use(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                "image_generation".to_owned(),
                json!({ "prompt": prompt }),
            ));
            let mut text = item["savedPath"].as_str().unwrap_or_default().to_owned();
            if let Some(failure) = item.get("failure").filter(|value| !value.is_null()) {
                append(&mut text, Some(&value_text(failure)));
            }
            out.push(Entry::tool_result(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                text,
                failed(item) || item.get("failure").is_some_and(|value| !value.is_null()),
            ));
        }
        "clock.sleep" => {
            let mut input = json!({});
            if let Some(duration) = item.get("durationMs").filter(|value| !value.is_null()) {
                input["duration_ms"] = duration.clone();
            }
            out.push(Entry::tool_use(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                "clock_sleep".to_owned(),
                input,
            ));
            out.push(Entry::tool_result(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                String::new(),
                false,
            ));
        }
        kind => {
            out.push(Entry::tool_use(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                kind.to_owned(),
                json!({}),
            ));
            let text = item
                .get("result")
                .filter(|value| !value.is_null())
                .map(value_text)
                .unwrap_or_default();
            out.push(Entry::tool_result(
                created_at.to_owned(),
                turn.clone(),
                id.to_owned(),
                text,
                failed(item),
            ));
        }
    }
}

/// A user message's text and the images it carried, in the order Codex wrote them. The adapter
/// cannot serve the bytes (it has no blob store), but the attachment stays in the message so the
/// prompt reads as the person sent it rather than as empty text.
fn user_content(item: &Value) -> Vec<Block> {
    if let Some(text) = item["content"].as_str() {
        return (!text.is_empty())
            .then(|| {
                vec![Block::Text {
                    text: text.to_owned(),
                }]
            })
            .unwrap_or_default();
    }
    let Some(parts) = item["content"].as_array() else {
        return Vec::new();
    };
    let mut blocks = Vec::new();
    for part in parts {
        if let Some(text) = part["text"].as_str().filter(|text| !text.is_empty()) {
            blocks.push(Block::Text {
                text: text.to_owned(),
            });
        } else if let Some(path) = part["path"].as_str()
            && let Some(media_type) = image_media_type(path)
        {
            blocks.push(Block::Image {
                hash: None,
                media_type: media_type.to_owned(),
            });
        } else {
            let url = part["image_url"]
                .as_str()
                .or_else(|| part["image_url"]["url"].as_str())
                .or_else(|| part["url"].as_str());
            if let Some(media_type) = url.and_then(data_url_media_type) {
                blocks.push(Block::Image {
                    hash: None,
                    media_type,
                });
            }
        }
    }
    blocks
}

fn image_media_type(path: &str) -> Option<&'static str> {
    let extension = path.rsplit('.').next()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "avif" => Some("image/avif"),
        "bmp" => Some("image/bmp"),
        "tif" | "tiff" => Some("image/tiff"),
        _ => None,
    }
}

fn data_url_media_type(url: &str) -> Option<String> {
    let (media_type, _) = url.strip_prefix("data:")?.split_once(';')?;
    media_type
        .starts_with("image/")
        .then(|| media_type.to_owned())
}

fn text_content(item: &Value) -> Option<String> {
    if let Some(text) = item["content"].as_str() {
        return (!text.is_empty()).then(|| text.to_owned());
    }
    let mut text = String::new();
    for part in item["content"].as_array()? {
        if let Some(part) = part["text"].as_str() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(part);
        }
    }
    (!text.is_empty()).then_some(text)
}

fn command_text(item: &Value) -> String {
    if let Some(command) = item["parsed_cmd"]
        .as_array()
        .and_then(|commands| commands.first())
        .and_then(|command| command["cmd"].as_str())
    {
        return command.to_owned();
    }
    if let Some(command) = item["command"].as_str() {
        return command.to_owned();
    }
    let Some(parts) = item["command"].as_array() else {
        return String::new();
    };
    let parts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
    if parts.len() >= 3
        && parts[0]
            .rsplit('/')
            .next()
            .is_some_and(|shell| matches!(shell, "bash" | "sh" | "zsh" | "fish"))
    {
        return parts[parts.len() - 1].to_owned();
    }
    parts.join(" ")
}

/// Tool inputs are records in Meka's schema; a provider that returned a bare value is carried
/// under `input` rather than dropped.
fn object(value: Value) -> Value {
    if value.is_object() {
        value
    } else if value.is_null() {
        json!({})
    } else {
        json!({ "input": value })
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

fn append(text: &mut String, extra: Option<&str>) {
    let Some(extra) = extra.filter(|extra| !extra.is_empty()) else {
        return;
    };
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(extra);
}

fn failed(item: &Value) -> bool {
    matches!(
        item["status"].as_str(),
        Some("failed" | "declined" | "error")
    ) || item["exit_code"].as_i64().is_some_and(|code| code != 0)
        || item["success"].as_bool() == Some(false)
        || item
            .get("failure")
            .is_some_and(|failure| !failure.is_null())
        || item.get("error").is_some_and(|error| !error.is_null())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use serde_json::json;
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "misakas-agent-history-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record(ordinal: u64, kind: &str, payload: Value) -> Value {
        json!({
            "timestamp": format!("2026-11-24T00:00:{:02}Z", ordinal % 60),
            "ordinal": ordinal,
            "type": kind,
            "payload": payload,
        })
    }

    fn event(ordinal: u64, payload: Value) -> Value {
        record(ordinal, "event_msg", payload)
    }

    fn completed(ordinal: u64, turn: &str, item: Value) -> Value {
        event(
            ordinal,
            json!({ "type": "item_completed", "turn_id": turn, "item": item }),
        )
    }

    fn rollout(home: &FsPath, thread: &str, lines: &[Value]) -> PathBuf {
        let dir = home.join("sessions").join("2026").join("11").join("24");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("rollout-2026-11-24T00-00-00-{thread}.jsonl"));
        let mut body = String::new();
        for line in lines {
            body.push_str(&serde_json::to_string(line).unwrap());
            body.push('\n');
        }
        fs::write(&path, body).unwrap();
        path
    }

    fn session(dir: &FsPath, thread: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("codex-thread"), thread).unwrap();
    }

    fn text(entry: &Entry) -> Option<&str> {
        match entry.content.first() {
            Some(Block::Text { text }) => Some(text),
            _ => None,
        }
    }

    #[test]
    fn routes_are_bound_to_the_session_router() {
        let _: Router<Sessions> = routes();
    }

    #[test]
    fn recorded_messages_and_tools_are_read_without_context_prompts() {
        let base = scratch("parse");
        let home = base.join("codex");
        let dir = base.join("state");
        session(&dir, "thread-a");
        rollout(
            &home,
            "thread-a",
            &[
                record(0, "session_meta", json!({"id": "thread-a"})),
                event(1, json!({"type": "task_started", "turn_id": "t1"})),
                record(
                    2,
                    "response_item",
                    json!({
                        "type": "message",
                        "role": "developer",
                        "content": [{"type": "input_text", "text": "SYSTEM INSTRUCTIONS"}],
                    }),
                ),
                completed(
                    3,
                    "t1",
                    json!({
                        "type": "UserMessage",
                        "id": "u1",
                        "content": [{"type": "text", "text": "first"}],
                    }),
                ),
                completed(
                    4,
                    "t1",
                    json!({
                        "type": "AgentMessage",
                        "id": "a1",
                        "content": [{"type": "Text", "text": "answer"}],
                    }),
                ),
                completed(
                    5,
                    "t1",
                    json!({
                        "type": "CommandExecution",
                        "id": "c1",
                        "command": ["bash", "-lc", "ls"],
                        "aggregated_output": "a.txt",
                        "exit_code": 0,
                        "status": "completed",
                    }),
                ),
                completed(
                    6,
                    "t2",
                    json!({
                        "type": "UserMessage",
                        "id": "u2",
                        "content": [{"type": "text", "text": "second"}],
                    }),
                ),
            ],
        );

        let entries = collect_session(&dir, Some(&home), 0).unwrap();
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].role, "user");
        assert_eq!(entries[0].turn_id.as_deref(), Some("t1"));
        assert_eq!(text(&entries[0]), Some("first"));
        assert_eq!(entries[1].role, "assistant");
        assert_eq!(text(&entries[1]), Some("answer"));
        assert!(matches!(
            &entries[2].content[0],
            Block::ToolUse { id, name, input }
                if id == "c1" && name == "shell_execute" && input["command"] == "ls"
        ));
        assert!(matches!(
            &entries[3].content[0],
            Block::ToolResult { tool_use_id, content, is_error }
                if tool_use_id == "c1"
                    && !is_error
                    && matches!(content.as_slice(), [ToolContent::Text { text }] if text == "a.txt")
        ));
        assert_eq!(text(&entries[4]), Some("second"));
        assert_eq!(entries[4].created_at, "2026-11-24T00:00:06Z");
        assert!(!entries.iter().any(|entry| {
            entry
                .content
                .iter()
                .any(|block| matches!(block, Block::Text { text } if text.contains("SYSTEM")))
        }));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn pages_are_exclusive_and_name_the_next_position_in_their_direction() {
        let base = scratch("pages");
        let entries: Vec<Entry> = (1..=5)
            .map(|position| {
                Entry::user(
                    format!("2026-11-24T00:00:0{position}Z"),
                    None,
                    vec![Block::Text {
                        text: format!("message {position}"),
                    }],
                )
            })
            .collect();
        let paginate = |before, after, limit| {
            page(
                &entries,
                &HistoryQuery {
                    before,
                    after,
                    limit,
                },
                "2".to_owned(),
            )
        };

        let last = paginate(None, None, Some(2));
        assert_eq!(last.position, 5);
        assert_eq!(
            last.items
                .iter()
                .map(|item| item.position)
                .collect::<Vec<_>>(),
            [4, 5]
        );
        assert_eq!(last.next_before, Some(4));
        assert_eq!(last.next_after, None);

        let older = paginate(Some(4), None, Some(2));
        assert_eq!(
            older
                .items
                .iter()
                .map(|item| item.position)
                .collect::<Vec<_>>(),
            [2, 3]
        );
        assert_eq!(older.next_before, Some(2));

        let oldest = paginate(Some(2), None, Some(2));
        assert_eq!(oldest.items[0].position, 1);
        assert_eq!(oldest.next_before, None);

        let newer = paginate(None, Some(2), Some(2));
        assert_eq!(
            newer
                .items
                .iter()
                .map(|item| item.position)
                .collect::<Vec<_>>(),
            [3, 4]
        );
        assert_eq!(newer.next_after, Some(4));

        let newest = paginate(None, Some(4), Some(2));
        assert_eq!(newest.items[0].position, 5);
        assert_eq!(newest.next_after, None);

        // A limit of zero is clamped to one, a large one to the whole conversation.
        let one = paginate(None, None, Some(0));
        assert_eq!(one.items.len(), 1);
        assert_eq!(one.items[0].position, 5);
        assert_eq!(one.next_before, Some(5));
        assert_eq!(paginate(None, None, Some(-9)).items.len(), 1);
        assert_eq!(paginate(None, None, Some(i64::MAX)).items.len(), 5);

        let none = paginate(Some(0), None, Some(2));
        assert!(none.items.is_empty());
        assert_eq!(none.position, 5);
        assert_eq!(none.next_before, None);
        assert_eq!(paginate(Some(-1), None, Some(2)).items.len(), 0);
        assert_eq!(paginate(None, Some(-1), Some(2)).items[0].position, 1);
        assert_eq!(paginate(None, Some(i64::MAX), Some(2)).items.len(), 0);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn history_base_prepends_the_parent_and_stops_where_the_fork_was_cut() {
        let base = scratch("base");
        let home = base.join("codex");
        let parent = base.join("parent");
        session(&parent, "parent-thread");
        rollout(
            &home,
            "parent-thread",
            &[
                record(0, "session_meta", json!({"id": "parent-thread"})),
                event(1, json!({"type": "task_started", "turn_id": "p1"})),
                completed(
                    2,
                    "p1",
                    json!({"type": "UserMessage", "id": "p-user", "content": [{"type": "text", "text": "old"}]}),
                ),
                completed(
                    3,
                    "p1",
                    json!({"type": "AgentMessage", "id": "p-agent", "content": [{"type": "Text", "text": "old answer"}]}),
                ),
                event(4, json!({"type": "task_complete", "turn_id": "p1"})),
            ],
        );
        let child = base.join("child");
        session(&child, "child-thread");
        rollout(
            &home,
            "child-thread",
            &[
                record(
                    0,
                    "session_meta",
                    json!({
                        "id": "child-thread",
                        "history_base": {
                            "thread_id": "parent-thread",
                            "end_ordinal_exclusive": 3,
                        },
                    }),
                ),
                event(1, json!({"type": "task_started", "turn_id": "c1"})),
                completed(
                    2,
                    "c1",
                    json!({"type": "UserMessage", "id": "c-user", "content": [{"type": "text", "text": "new"}]}),
                ),
                completed(
                    3,
                    "c1",
                    json!({"type": "AgentMessage", "id": "c-agent", "content": [{"type": "Text", "text": "new answer"}]}),
                ),
            ],
        );

        let entries = collect_session(&child, Some(&home), 0).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(text(&entries[0]), Some("old"));
        assert_eq!(text(&entries[1]), Some("new"));
        assert_eq!(text(&entries[2]), Some("new answer"));
        assert!(
            !entries
                .iter()
                .any(|entry| text(entry) == Some("old answer"))
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_revision_branch_inherits_only_through_its_revised_turn() {
        let base = scratch("branch");
        let home = base.join("codex");
        let source = base.join("source");
        session(&source, "source-thread");
        rollout(
            &home,
            "source-thread",
            &[
                record(0, "session_meta", json!({"id": "source-thread"})),
                event(1, json!({"type": "task_started", "turn_id": "t1"})),
                completed(
                    2,
                    "t1",
                    json!({"type": "UserMessage", "id": "keep", "content": [{"type": "text", "text": "keep"}]}),
                ),
                completed(
                    3,
                    "t1",
                    json!({"type": "AgentMessage", "id": "kept", "content": [{"type": "Text", "text": "kept answer"}]}),
                ),
                event(4, json!({"type": "task_started", "turn_id": "t2"})),
                completed(
                    5,
                    "t2",
                    json!({"type": "UserMessage", "id": "drop", "content": [{"type": "text", "text": "drop"}]}),
                ),
                completed(
                    6,
                    "t2",
                    json!({"type": "AgentMessage", "id": "dropped", "content": [{"type": "Text", "text": "dropped answer"}]}),
                ),
            ],
        );
        let branch = base.join("branch");
        session(&branch, "branch-thread");
        fs::write(
            branch.join("branch.json"),
            serde_json::to_vec(&json!({
                "source": std::fs::canonicalize(&source).unwrap(),
                "through": "t1",
            }))
            .unwrap(),
        )
        .unwrap();
        rollout(
            &home,
            "branch-thread",
            &[
                record(0, "session_meta", json!({"id": "branch-thread"})),
                event(1, json!({"type": "task_started", "turn_id": "b1"})),
                completed(
                    2,
                    "b1",
                    json!({"type": "UserMessage", "id": "branch", "content": [{"type": "text", "text": "branch new"}]}),
                ),
            ],
        );

        let entries = collect_session(&branch, Some(&home), 0).unwrap();
        assert_eq!(
            entries.iter().filter_map(text).collect::<Vec<_>>(),
            ["keep", "kept answer", "branch new"]
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn legacy_events_are_read_until_item_completed_takes_over() {
        let base = scratch("legacy");
        let home = base.join("codex");
        let dir = base.join("state");
        session(&dir, "thread-legacy");
        rollout(
            &home,
            "thread-legacy",
            &[
                record(0, "session_meta", json!({"id": "thread-legacy"})),
                event(1, json!({"type": "task_started", "turn_id": "old"})),
                event(
                    2,
                    json!({"type": "user_message", "message": "legacy prompt"}),
                ),
                event(
                    3,
                    json!({"type": "agent_message", "message": "legacy answer"}),
                ),
                event(4, json!({"type": "task_started", "turn_id": "new"})),
                completed(
                    5,
                    "new",
                    json!({"type": "UserMessage", "id": "new", "content": [{"type": "text", "text": "modern prompt"}]}),
                ),
            ],
        );

        let entries = collect_session(&dir, Some(&home), 0).unwrap();
        assert_eq!(
            entries.iter().filter_map(text).collect::<Vec<_>>(),
            ["legacy prompt", "legacy answer", "modern prompt"]
        );
        assert_eq!(entries[2].turn_id.as_deref(), Some("new"));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn an_unknown_or_unwritten_session_is_not_an_error() {
        let base = scratch("missing");
        let dir = base.join("state");
        fs::create_dir_all(&dir).unwrap();
        assert!(collect_session(&dir, Some(&base), 0).unwrap().is_empty());

        let error = respond(
            None,
            Some(&base),
            99,
            HistoryQuery {
                before: None,
                after: None,
                limit: None,
            },
        )
        .unwrap_err();
        assert_eq!(error.status, StatusCode::NOT_FOUND);
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn the_response_carries_the_position_etag_and_studio_json() {
        let base = scratch("response");
        let home = base.join("codex");
        let dir = base.join("state");
        session(&dir, "thread-response");
        rollout(
            &home,
            "thread-response",
            &[
                record(0, "session_meta", json!({"id": "thread-response"})),
                completed(
                    1,
                    "t1",
                    json!({"type": "UserMessage", "id": "u", "content": [{"type": "text", "text": "hello"}]}),
                ),
                completed(
                    2,
                    "t1",
                    json!({"type": "AgentMessage", "id": "a", "content": [{"type": "Text", "text": "hi"}]}),
                ),
            ],
        );

        let response = respond(
            Some(&dir),
            Some(&home),
            2,
            HistoryQuery {
                before: None,
                after: None,
                limit: None,
            },
        )
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(response.headers()[header::ETAG], "\"2\"");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["session_id"], "2");
        assert_eq!(body["position"], 2);
        assert_eq!(body["items"][0]["type"], "message");
        assert_eq!(body["items"][0]["position"], 1);
        assert_eq!(body["items"][0]["role"], "user");
        assert_eq!(body["items"][0]["content"][0]["text"], "hello");
        assert_eq!(body["items"][1]["turn_id"], "t1");
        assert!(body.get("next_before").is_none());
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn the_handler_serves_an_unwritten_session_and_refuses_an_unknown_one() {
        let base = scratch("handler");
        let state = base.join("state");
        fs::create_dir_all(&state).unwrap();
        let sessions = Sessions::open(
            state,
            |_| unreachable!("history reading starts no chat"),
            |_, _| Ok(()),
        )
        .unwrap();

        let response = history(
            State(sessions.clone()),
            Path(1),
            Query(HistoryQuery {
                before: None,
                after: None,
                limit: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::ETAG], "\"0\"");

        let error = history(
            State(sessions),
            Path(99),
            Query(HistoryQuery {
                before: None,
                after: None,
                limit: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, StatusCode::NOT_FOUND);
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn the_route_serves_history_and_refuses_an_unknown_session() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpListener, TcpStream},
        };

        let base = scratch("route");
        let state = base.join("state");
        fs::create_dir_all(&state).unwrap();
        let sessions = Sessions::open(
            state,
            |_| unreachable!("history reading starts no chat"),
            |_, _| Ok(()),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, routes().with_state(sessions))
                .await
                .unwrap();
        });
        async fn get(addr: std::net::SocketAddr, path: &str) -> String {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let request =
                format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).await.unwrap();
            String::from_utf8(bytes).unwrap()
        }

        let response = get(addr, "/meka/v1/sessions/1/history").await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(
            response.to_ascii_lowercase().contains("etag: \"0\""),
            "{response}"
        );
        assert!(response.contains("\"session_id\":\"1\""), "{response}");

        let response = get(addr, "/meka/v1/sessions/99/history").await;
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        assert!(response.contains("application/problem+json"), "{response}");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn prompt_images_remain_as_unavailable_attachments() {
        let mut entries = Vec::new();
        push_item(
            &json!({
                "type": "UserMessage",
                "id": "u",
                "content": [
                    {"type": "local_image", "path": "/tmp/a.png"},
                    {"type": "input_image", "image_url": "data:image/jpeg;base64,AAAA"},
                    {"type": "text", "text": "look"},
                ],
            }),
            "2026-11-24T00:00:00Z",
            &None,
            &mut entries,
        );
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            &entries[0].content[0],
            Block::Image { hash: None, media_type } if media_type == "image/png"
        ));
        assert!(matches!(
            &entries[0].content[1],
            Block::Image { hash: None, media_type } if media_type == "image/jpeg"
        ));
        assert!(matches!(
            &entries[0].content[2],
            Block::Text { text } if text == "look"
        ));
    }

    #[test]
    fn a_failed_command_is_a_tool_error() {
        let mut entries = Vec::new();
        push_item(
            &json!({
                "type": "CommandExecution",
                "id": "c",
                "command": ["bash", "-lc", "false"],
                "aggregated_output": "",
                "exit_code": 1,
                "status": "completed",
            }),
            "2026-11-24T00:00:00Z",
            &None,
            &mut entries,
        );
        assert!(matches!(
            &entries[1].content[0],
            Block::ToolResult { is_error: true, .. }
        ));
    }
}
