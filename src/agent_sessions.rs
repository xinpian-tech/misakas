//! Meka's session listing and detail, answered by the local Studio adapter.
//!
//! Studio's sidebar reads `GET /meka/v1/sessions` and an opened conversation reads
//! `GET /meka/v1/sessions/{id}`. Both are Meka's HTTP API, whose shapes are
//! `studio/src/api/schema.d.ts`: `ListSessionsResponse` of `ListedSession`s, and `SessionResponse`
//! (a `SessionView` plus the live facts only the process holding a session knows). This adapter
//! answers them from what a Misakas session actually is—a number, a folder, a `summary.json` and
//! the `meta.json` recorded beside it—so Studio draws its list without a Meka server behind it.
//! Merge these routes beside the other Studio adapter modules, inside `local_only`.
//!
//! Four things Meka has and this adapter does not, and how each is answered without inventing a
//! fact:
//!
//! * **A UUID.** A Misakas session is numbered. Its `id` is that number in decimal, as a string
//!   because the wire's ids are strings. Studio only echoes an id back into a path or compares
//!   ids, so the spelling costs nothing; `Format: uuid` in the schema describes Meka's ids, not a
//!   check its client makes.
//! * **Conversation search.** A listing must not open Codex—one provider process per row—so `q`
//!   searches what is recorded without it: the title and the preview (the conversation's last
//!   message). Words match case-insensitively as substrings, every word must appear in one of the
//!   two, and a session whose title holds every word ranks first, as Meka's does. `excerpt` is the
//!   preview's first line holding a term, whitespace-collapsed and cut, and is omitted for a
//!   title-only hit, as the schema says. A conversation's older messages were never recorded here,
//!   so a word said earlier is not found.
//! * **Profiles, projects, pins, sub-agents, checklists and token spend.** Misakas runs one Codex
//!   profile in this process: `profile` is `codex`, `project` is empty, and `pinned_at` and
//!   `parent_id` are omitted because nothing sets them. No checklist is tracked, so `checklist` is
//!   omitted. `usage` is four zeros because the adapter does not record what a turn spent and the
//!   schema makes the object required. `include_children` is accepted and changes nothing: no
//!   session here is a sub-agent, so `parent` answers an empty page, as every filter naming
//!   something no session has does.
//!
//! `permission` is `read` and `approvals` is false because that is how Codex runs: `codex.rs`
//! passes `sandbox: read-only` and `approvalPolicy: never`, so a call above the level is refused,
//! never submitted for approval. `capabilities` says the same in the flags it can: no prompt is
//! raised, no elicitation is accepted, and no reasoning is streamed.
//!
//! **Legacy sessions.** A session made before `meta.json` existed has only its folder and
//! `summary.json`. Its `created_at` is the folder's birth time and its `updated_at` the summary's
//! last write—the file system's reckoning, not recorded instants—its `working_directory` is
//! omitted rather than invented, and its `turn_count` is zero rather than a guess. Everything else
//! is answered as for any other session. A record that cannot be read, or whose instants are not
//! RFC 3339, is replaced the same way rather than carried to the wire.
//!
//! **Live facts.** `turn_in_flight` is read from the chat this process already holds; a dormant
//! session is not in flight. `requests_pending` is zero for a session this process holds and
//! omitted for one it does not, and `inbox_pending` says the same on a detail read only, since
//! that is where Meka reports it. Reading a row never starts a chat: only `Sessions::chat` does,
//! and a listing must not.
//!
//! **A recorded change.** `updated_at` moves when the recorded title or preview changes—when
//! something is said—not when a thread is merely opened and replayed, so opening a session cannot
//! reorder the list or make it look unread again.
//!
//! Paging is a cursor of this adapter's own: base64url of `{"v":1,"id":<number>}`, naming the last
//! row of the page just read. A cursor names a row rather than an offset, so a session updated
//! between pages can move across it. A cursor that is not one of these is refused with `422`
//! (`invalid-body`), as is one sent beside `q`; a search answers its best `limit` and has none.
//! Rows are newest `updated_at` first, ties by higher id. Misakas has no pins, so no row sorts into
//! Meka's pinned group. `limit` is Meka's: 50 by default and 1..=200, or 20 and 1..=100 with `q`.
//! Filters that name nothing here (`pinned=true`, a named project, a profile other than `codex`, a
//! parent) answer an empty page rather than an error, as Meka's listing does for a value no
//! session has.

use crate::sessions::{SessionInfo, Sessions, parse_rfc3339};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

/// Every session, paged.
const LIST: &str = "/meka/v1/sessions";
/// One session.
const DETAIL: &str = "/meka/v1/sessions/{id}";

/// The one profile every session runs on. `codex.rs` builds the provider; there is no second.
const PROFILE: &str = "codex";
/// The level every session runs at: `codex.rs` starts the provider read-only and never asks.
const PERMISSION: &str = "read";
/// Meka cuts a title to this many characters.
const TITLE_LIMIT: usize = 200;
/// How much of the matching line an `excerpt` keeps.
const EXCERPT_LIMIT: usize = 160;
/// The cursor encoding this adapter issues, so an older or foreign shape is refused.
const CURSOR_VERSION: u8 = 1;

/// Meka's two session reads.
pub fn routes() -> Router<Sessions> {
    Router::new()
        .route(LIST, get(list))
        .route(DETAIL, get(detail))
}

/// Everything Studio may ask a listing for, as Meka's `list_sessions` operation describes it.
#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    /// Search words. Blank is no search.
    #[serde(default)]
    q: Option<String>,
    /// How many rows at most; clamped as Meka clamps it.
    #[serde(default)]
    limit: Option<i64>,
    /// The `next_cursor` of the page just read.
    #[serde(default)]
    cursor: Option<String>,
    /// Accepted, and nothing to add: no session here is a sub-agent.
    #[allow(dead_code)]
    #[serde(default)]
    include_children: Option<bool>,
    /// Only sessions whose recorded working directory is this one.
    #[serde(default)]
    working_directory: Option<String>,
    /// Only sessions on this project; empty names the sessions on none.
    #[serde(default)]
    project: Option<String>,
    /// Only the sub-agents this session spawned. Misakas spawns none.
    #[serde(default)]
    parent: Option<String>,
    /// Only sessions on this profile.
    #[serde(default)]
    profile: Option<String>,
    /// Only pinned (`true`) or only unpinned (`false`) sessions.
    #[serde(default)]
    pinned: Option<bool>,
    /// Only sessions changed after this RFC 3339 instant.
    #[serde(default)]
    updated_since: Option<String>,
}

/// Meka's `SessionView` under `SessionResponse`: the row, with the live facts it could tell.
///
/// The optional members Meka models but this adapter never emits—`pinned_at`, `parent_id`,
/// `last_turn`, `checklist`—are absent rather than null; every one is optional in the schema, and
/// the module docs say why none has a value here.
#[derive(Debug, Serialize)]
pub(crate) struct SessionResponse {
    id: String,
    title: String,
    profile: &'static str,
    project: &'static str,
    created_at: String,
    updated_at: String,
    permission: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    working_directory: Option<String>,
    turn_count: u64,
    usage: Usage,
    approvals: bool,
    capabilities: Capabilities,
    turn_in_flight: bool,
    /// Reported for a loaded session on a detail read, as Meka reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    inbox_pending: Option<u64>,
    /// Reported for a session this process holds, on the listing too, as Meka reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    requests_pending: Option<u64>,
}

/// Meka's `TurnUsage`. The adapter records no spend, and the schema has no "unknown", so every
/// field is zero rather than a figure nothing measured.
#[derive(Debug, Serialize)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
}

impl Usage {
    const ZERO: Self = Self {
        input_tokens: 0,
        output_tokens: 0,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
    };
}

/// Meka's `SessionCapabilities`, as this adapter truthfully declares them.
#[derive(Debug, Serialize)]
struct Capabilities {
    /// No approval is ever put in front of a person: `codex.rs` denies above the level at once.
    supports_permission_prompts: bool,
    /// No reasoning delta is streamed.
    supports_reasoning_stream: bool,
    /// No MCP elicitation is accepted.
    supports_elicitation: bool,
    /// Nothing parks for an absent client to answer on return.
    answers_prompts_on_return: bool,
}

impl Capabilities {
    const NONE: Self = Self {
        supports_permission_prompts: false,
        supports_reasoning_stream: false,
        supports_elicitation: false,
        answers_prompts_on_return: false,
    };
}

/// Meka's `ListedSession`: a row, and the words a search found it by.
#[derive(Debug, Serialize)]
struct ListedSession {
    #[serde(flatten)]
    session: SessionResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    excerpt: Option<String>,
}

/// Meka's `ListSessionsResponse`.
#[derive(Debug, Serialize)]
struct ListResponse {
    sessions: Vec<ListedSession>,
    /// Present when more sessions remain; a search never has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

/// Answers `GET /meka/v1/sessions`.
async fn list(
    State(sessions): State<Sessions>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<ListResponse>, Problem> {
    let Query(query) = query.map_err(|_| {
        Problem::bad_request(
            "Expected a numeric `limit`, a boolean `pinned` or `include_children`, and a `cursor` \
             this server issued.",
        )
    })?;
    listing(&sessions, &query).map(Json)
}

/// Answers `GET /meka/v1/sessions/{id}`. A session being prepared for a revision is not visible,
/// as it is not on the native list, and an id no visible session has is a `404`.
async fn detail(
    State(sessions): State<Sessions>,
    Path(id): Path<String>,
) -> Result<Json<SessionResponse>, Problem> {
    let id = id
        .parse::<u64>()
        .map_err(|_| Problem::not_found("That session is not here."))?;
    let info = sessions
        .session_info(id)
        .ok_or_else(|| Problem::not_found("That session is not here."))?;
    Ok(Json(response(&info, true)))
}

/// A listing's row, with what it sorts by kept beside it.
struct Row {
    id: u64,
    /// Seconds since the epoch, so a hand-edited offset sorts by the instant it names.
    updated: i64,
    /// Whether the title holds every search word, which ranks it first.
    title_hit: bool,
    listed: ListedSession,
}

/// The listing `query` asks for.
fn listing(sessions: &Sessions, query: &ListQuery) -> Result<ListResponse, Problem> {
    let words: Vec<String> = query
        .q
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    let searching = !words.is_empty();
    if searching && query.cursor.is_some() {
        return Err(Problem::unprocessable(
            "A search answers its best `limit` and pages no further, so it takes no `cursor`.",
        ));
    }
    let cursor = query.cursor.as_deref().map(decode_cursor).transpose()?;
    let since = match query.updated_since.as_deref() {
        Some(text) => Some(parse_rfc3339(text).ok_or_else(|| {
            Problem::bad_request(
                "`updated_since` must be an RFC 3339 instant, such as 2024-01-02T03:04:05Z.",
            )
        })?),
        None => None,
    };
    let asked_directory = query.working_directory.as_deref().map(canonical_or_literal);
    // A filter naming something no session here has selects nothing, and an empty page is what
    // Meka answers such a filter with.
    if query.pinned == Some(true)
        || query.parent.is_some()
        || query
            .project
            .as_deref()
            .is_some_and(|project| !project.is_empty())
        || query
            .profile
            .as_deref()
            .is_some_and(|profile| profile != PROFILE)
    {
        return Ok(ListResponse {
            sessions: Vec::new(),
            next_cursor: None,
        });
    }
    let mut rows = Vec::new();
    for info in sessions.session_infos() {
        let updated = parse_rfc3339(&info.metadata.updated_at).unwrap_or(0);
        if since.is_some_and(|since| updated <= since) {
            continue;
        }
        if let Some(asked) = &asked_directory
            && info.metadata.working_directory.as_ref() != Some(asked)
        {
            continue;
        }
        let (title_hit, excerpt) = if searching {
            match search(&info, &words) {
                Some(hit) => (hit.title, hit.excerpt),
                None => continue,
            }
        } else {
            (false, None)
        };
        let id = info.id;
        rows.push(Row {
            id,
            updated,
            title_hit,
            listed: ListedSession {
                session: response(&info, false),
                excerpt,
            },
        });
    }
    rows.sort_by(|a, b| {
        b.title_hit
            .cmp(&a.title_hit)
            .then(b.updated.cmp(&a.updated))
            .then(b.id.cmp(&a.id))
    });
    if rows.is_empty() {
        return Ok(ListResponse {
            sessions: Vec::new(),
            next_cursor: None,
        });
    }
    // A cursor names the last row read. Deleting that session between pages makes the cursor
    // unusable, and saying so beats silently skipping whatever took its place.
    let start = match cursor {
        Some(id) => rows
            .iter()
            .position(|row| row.id == id)
            .map(|at| at + 1)
            .ok_or_else(|| {
                Problem::unprocessable(
                    "That `cursor` names no session in this listing; read the first page again.",
                )
            })?,
        None => 0,
    };
    let limit = page_size(searching, query.limit);
    let mut rest = rows.into_iter().skip(start).peekable();
    let mut last_id = None;
    let mut page = Vec::new();
    for row in rest.by_ref().take(limit) {
        last_id = Some(row.id);
        page.push(row.listed);
    }
    let next_cursor = if searching || rest.peek().is_none() {
        None
    } else {
        last_id.map(encode_cursor)
    };
    Ok(ListResponse {
        sessions: page,
        next_cursor,
    })
}

/// Meka's page size: 50 by default and 1..=200, or 20 and 1..=100 while searching.
fn page_size(searching: bool, requested: Option<i64>) -> usize {
    let (default, most) = if searching { (20, 100) } else { (50, 200) };
    requested.unwrap_or(default).clamp(1, most) as usize
}

/// Meka's row for a session.
pub(crate) fn response(info: &SessionInfo, detail: bool) -> SessionResponse {
    SessionResponse {
        id: info.id.to_string(),
        title: collapsed(&info.title, TITLE_LIMIT),
        profile: PROFILE,
        project: "",
        created_at: info.metadata.created_at.clone(),
        updated_at: info.metadata.updated_at.clone(),
        permission: PERMISSION,
        working_directory: info.metadata.working_directory.clone(),
        turn_count: info.metadata.turn_count,
        usage: Usage::ZERO,
        approvals: false,
        capabilities: Capabilities::NONE,
        turn_in_flight: info.turn_in_flight,
        inbox_pending: (detail && info.resident).then_some(0),
        requests_pending: info.resident.then_some(0),
    }
}

/// A search hit: whether the title alone found it, and the line to show when it did not.
struct Hit {
    title: bool,
    excerpt: Option<String>,
}

/// `info` as a hit for `words`, or none when it does not hold every one.
fn search(info: &SessionInfo, words: &[String]) -> Option<Hit> {
    let title = info.title.to_lowercase();
    let preview = info.preview.to_lowercase();
    if !words
        .iter()
        .all(|word| title.contains(word) || preview.contains(word))
    {
        return None;
    }
    let title_hit = words.iter().all(|word| title.contains(word));
    Some(Hit {
        title: title_hit,
        excerpt: if title_hit {
            None
        } else {
            excerpt(&info.preview, words)
        },
    })
}

/// The preview's first line holding a query term, collapsed and cut. `None` when every word was
/// found in the title or spread across lines no single one holds.
fn excerpt(preview: &str, words: &[String]) -> Option<String> {
    let line = preview.lines().find(|line| {
        let line = line.to_lowercase();
        words.iter().any(|word| line.contains(word))
    })?;
    let text = collapsed(line, EXCERPT_LIMIT);
    (!text.is_empty()).then_some(text)
}

/// `text` with its whitespace runs collapsed to one space, cut to `limit` characters.
fn collapsed(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

/// `asked` in the spelling a session records, when it can be canonicalized; the literal string
/// otherwise, so a directory that no longer exists still matches the record of what it was.
fn canonical_or_literal(asked: &str) -> String {
    std::fs::canonicalize(asked)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| asked.to_owned())
}

/// The cursor of the page that follows the row `id`.
fn encode_cursor(id: u64) -> String {
    let cursor = Cursor {
        v: CURSOR_VERSION,
        id,
    };
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).expect("a cursor is serializable"))
}

/// The row `text` names, when it is a cursor this adapter issued.
fn decode_cursor(text: &str) -> Result<u64, Problem> {
    URL_SAFE_NO_PAD
        .decode(text)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Cursor>(&bytes).ok())
        .filter(|cursor| cursor.v == CURSOR_VERSION)
        .map(|cursor| cursor.id)
        .ok_or_else(|| Problem::unprocessable("That `cursor` is not one this server issued."))
}

/// The cursor's wire form. `deny_unknown_fields` and the version keep a foreign string from
/// reading as one of ours.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    v: u8,
    id: u64,
}

/// A problem, as Meka Studio's schema answers one.
#[derive(Debug, Serialize)]
struct Problem {
    /// `urn:meka-studio:` and what kind of problem it is.
    #[serde(rename = "type")]
    kind: String,
    /// The kind of problem, in words.
    title: &'static str,
    /// The HTTP status.
    status: u16,
    /// What went wrong this time.
    detail: String,
}

impl Problem {
    fn new(status: StatusCode, kind: &str, title: &'static str, detail: impl Into<String>) -> Self {
        Self {
            kind: format!("urn:meka-studio:{kind}"),
            title,
            status: status.as_u16(),
            detail: detail.into(),
        }
    }

    fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid-request",
            "Invalid request",
            detail,
        )
    }

    /// Meka answers a cursor it did not issue, or one sent beside `q`, with `422` `invalid-body`.
    fn unprocessable(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid-body",
            "Invalid request",
            detail,
        )
    }

    fn not_found(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not-found", "Not found", detail)
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = (status, Json(self)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat::{Chat, ChatAdapter, Conversation, Message, Prompt, Status},
        sessions::Metadata,
    };
    use serde_json::{Value, json};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::{mpsc, watch},
    };

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "misakas-agent-sessions-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn folder(root: &Path, id: u64) -> PathBuf {
        let dir = if id == 1 {
            root.to_path_buf()
        } else {
            root.join("sessions").join(id.to_string())
        };
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_summary(root: &Path, id: u64, title: &str, preview: &str) {
        std::fs::write(
            folder(root, id).join("summary.json"),
            json!({"id": id, "title": title, "preview": preview}).to_string(),
        )
        .unwrap();
    }

    fn write_meta(root: &Path, id: u64, created: &str, updated: &str, directory: Option<&str>) {
        let mut meta = json!({"created_at": created, "updated_at": updated, "turn_count": 0});
        if let Some(directory) = directory {
            meta["working_directory"] = json!(directory);
        }
        std::fs::write(folder(root, id).join("meta.json"), meta.to_string()).unwrap();
    }

    fn no_chat(root: PathBuf) -> Sessions {
        Sessions::open(
            root,
            |_| unreachable!("a session read opens no chat"),
            |_, _| Ok(()),
        )
        .unwrap()
    }

    /// Three sessions, with `updated_at` out of id order: 2, then 3, then 1.
    fn fixture(name: &str) -> (PathBuf, Sessions) {
        let root = scratch(name);
        write_summary(&root, 1, "Older conversation", "How do I read a file?");
        write_meta(
            &root,
            1,
            "2024-01-01T00:00:01Z",
            "2024-01-01T00:00:01Z",
            Some("/work"),
        );
        write_summary(
            &root,
            2,
            "Rust borrowing in practice",
            "The compiler checks it.",
        );
        write_meta(
            &root,
            2,
            "2024-01-01T00:00:02Z",
            "2024-01-01T00:00:03Z",
            None,
        );
        write_summary(
            &root,
            3,
            "Middle conversation",
            "borrowing rules in Rust, explained",
        );
        write_meta(
            &root,
            3,
            "2024-01-01T00:00:03Z",
            "2024-01-01T00:00:02Z",
            None,
        );
        let sessions = no_chat(root.clone());
        (root, sessions)
    }

    fn ids(body: &Value) -> Vec<&str> {
        body["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect()
    }

    /// Every member `SessionResponse` requires, with the JSON type the schema gives it, and none
    /// of the optional ones this adapter never emits.
    fn assert_row_shape(row: &Value) {
        for key in [
            "id",
            "title",
            "profile",
            "project",
            "created_at",
            "updated_at",
            "permission",
            "turn_count",
            "usage",
            "approvals",
            "capabilities",
            "turn_in_flight",
        ] {
            assert!(row.get(key).is_some(), "`{key}` is missing from {row}");
        }
        for key in [
            "parent_id",
            "pinned_at",
            "last_turn",
            "checklist",
            "excerpt",
            "excerpt_position",
        ] {
            assert!(row.get(key).is_none(), "`{key}` is unexpected in {row}");
        }
        assert!(row["id"].is_string(), "{row}");
        assert!(row["title"].is_string(), "{row}");
        assert_eq!(row["profile"], PROFILE);
        assert_eq!(row["project"], "");
        assert_eq!(row["permission"], PERMISSION);
        assert!(row["turn_count"].is_u64(), "{row}");
        assert!(row["approvals"].is_boolean(), "{row}");
        assert!(row["turn_in_flight"].is_boolean(), "{row}");
        for token in [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ] {
            assert!(row["usage"][token].is_u64(), "{row}");
        }
        for capability in [
            "supports_permission_prompts",
            "supports_reasoning_stream",
            "supports_elicitation",
            "answers_prompts_on_return",
        ] {
            assert!(
                row["capabilities"][capability].is_boolean(),
                "`{capability}` in {row}"
            );
        }
        assert!(
            parse_rfc3339(row["created_at"].as_str().unwrap()).is_some(),
            "{row}"
        );
        assert!(
            parse_rfc3339(row["updated_at"].as_str().unwrap()).is_some(),
            "{row}"
        );
    }

    struct Answer {
        status: u16,
        content_type: String,
        body: Value,
    }

    async fn serve(sessions: Sessions) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, routes().with_state(sessions))
                .await
                .unwrap();
        });
        addr
    }

    /// Answers `GET path` through a served router, so extraction, status and headers are the
    /// route's own and no HTTP client is a dependency.
    async fn get(addr: std::net::SocketAddr, path: &str) -> Answer {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let response = String::from_utf8(bytes).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let mut lines = head.lines();
        let status = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let content_type = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map_or_else(String::new, |(_, value)| value.trim().to_owned());
        Answer {
            status,
            content_type,
            body: serde_json::from_str(body).unwrap_or(Value::Null),
        }
    }

    #[test]
    fn routes_are_bound_to_the_session_router() {
        let _: Router<Sessions> = routes();
    }

    #[tokio::test]
    async fn the_listing_is_newest_first_and_wire_compatible() {
        let (root, sessions) = fixture("listing");
        let addr = serve(sessions).await;
        let answer = get(addr, "/meka/v1/sessions").await;
        assert_eq!(answer.status, 200);
        assert_eq!(answer.content_type, "application/json");
        assert!(answer.body.get("next_cursor").is_none());
        assert_eq!(ids(&answer.body), ["2", "3", "1"]);
        let rows = answer.body["sessions"].as_array().unwrap();
        for row in rows {
            assert_row_shape(row);
            // No session is resident, so no live count is reported.
            assert!(row.get("inbox_pending").is_none(), "{row}");
            assert!(row.get("requests_pending").is_none(), "{row}");
        }
        assert_eq!(rows[0]["title"], "Rust borrowing in practice");
        assert_eq!(rows[0]["turn_count"], 0);
        assert!(rows[0].get("working_directory").is_none());
        assert_eq!(rows[2]["working_directory"], "/work");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn paging_answers_only_cursors_it_issued() {
        let (root, sessions) = fixture("paging");
        let addr = serve(sessions).await;
        let first = get(addr, "/meka/v1/sessions?limit=2").await;
        assert_eq!(first.status, 200);
        assert_eq!(ids(&first.body), ["2", "3"]);
        let cursor = first.body["next_cursor"].as_str().unwrap().to_owned();
        let second = get(addr, &format!("/meka/v1/sessions?limit=2&cursor={cursor}")).await;
        assert_eq!(second.status, 200);
        assert_eq!(ids(&second.body), ["1"]);
        assert!(second.body.get("next_cursor").is_none());
        // Meka clamps the page size rather than refusing it.
        assert_eq!(
            ids(&get(addr, "/meka/v1/sessions?limit=0").await.body),
            ["2"]
        );
        assert_eq!(
            ids(&get(addr, "/meka/v1/sessions?limit=-9").await.body),
            ["2"]
        );
        assert_eq!(
            ids(&get(addr, "/meka/v1/sessions?limit=500").await.body),
            ["2", "3", "1"]
        );
        for path in [
            "/meka/v1/sessions?cursor=nonsense",
            // `{"v":2,"id":2}`, a shape no version of this adapter issues.
            "/meka/v1/sessions?cursor=eyJ2IjoyLCJpZCI6Mn0",
            "/meka/v1/sessions?q=rust&cursor=abc",
            "/meka/v1/sessions?profile=other&pinned=true&cursor=abc",
        ] {
            let answer = get(addr, path).await;
            assert_eq!(answer.status, 422, "{path}");
            assert_eq!(answer.content_type, "application/problem+json", "{path}");
            assert_eq!(answer.body["status"], 422, "{path}");
            assert!(
                answer.body["type"]
                    .as_str()
                    .unwrap()
                    .ends_with("invalid-body"),
                "{path}: {}",
                answer.body
            );
        }
        // A cursor whose row the filters exclude names no session in the listing.
        let answer = get(
            addr,
            &format!("/meka/v1/sessions?profile=codex&cursor={cursor}"),
        )
        .await;
        assert_eq!(answer.status, 200);
        assert_eq!(ids(&answer.body), ["1"]);
        let excluded = get(
            addr,
            &format!("/meka/v1/sessions?working_directory=/work&cursor={cursor}"),
        )
        .await;
        assert_eq!(excluded.status, 422);
        assert!(
            excluded.body["type"]
                .as_str()
                .unwrap()
                .ends_with("invalid-body")
        );
        // A filter that selects nothing answers an empty page, even beside a well-formed cursor.
        let empty = get(
            addr,
            &format!("/meka/v1/sessions?profile=other&cursor={cursor}"),
        )
        .await;
        assert_eq!(empty.status, 200);
        assert!(ids(&empty.body).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn search_finds_recorded_words_and_ranks_titles_first() {
        let (root, sessions) = fixture("search");
        let addr = serve(sessions).await;
        let found = get(addr, "/meka/v1/sessions?q=borrowing").await;
        assert_eq!(found.status, 200);
        assert_eq!(ids(&found.body), ["2", "3"]);
        assert!(found.body.get("next_cursor").is_none());
        let rows = found.body["sessions"].as_array().unwrap();
        // The title holds the word, so there is no excerpt, as the schema says.
        assert!(rows[0].get("excerpt").is_none(), "{}", rows[0]);
        assert_eq!(rows[1]["excerpt"], "borrowing rules in Rust, explained");
        // Every word must appear; the title holding all of them ranks first.
        let both = get(addr, "/meka/v1/sessions?q=rust+borrowing").await;
        assert_eq!(ids(&both.body), ["2", "3"]);
        let none = get(addr, "/meka/v1/sessions?q=absent").await;
        assert_eq!(none.status, 200);
        assert!(ids(&none.body).is_empty());
        assert!(none.body.get("next_cursor").is_none());
        // A search answers its best `limit`, clamped to 1..=100, and never pages.
        let short = get(addr, "/meka/v1/sessions?q=borrowing&limit=1").await;
        assert_eq!(ids(&short.body), ["2"]);
        assert!(short.body.get("next_cursor").is_none());
        let zero = get(addr, "/meka/v1/sessions?q=borrowing&limit=0").await;
        assert_eq!(ids(&zero.body), ["2"]);
        // A blank search is no search at all.
        let blank = get(addr, "/meka/v1/sessions?q=").await;
        assert_eq!(ids(&blank.body), ["2", "3", "1"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn filters_answer_empty_pages_rather_than_errors() {
        let (root, sessions) = fixture("filters");
        let addr = serve(sessions).await;
        let count = |body: &Value| body["sessions"].as_array().unwrap().len();
        // Nothing is pinned, and nothing here is a sub-agent or on a project.
        assert_eq!(
            count(&get(addr, "/meka/v1/sessions?pinned=true").await.body),
            0
        );
        assert_eq!(
            count(&get(addr, "/meka/v1/sessions?pinned=false").await.body),
            3
        );
        assert_eq!(
            count(&get(addr, "/meka/v1/sessions?project=alpha").await.body),
            0
        );
        assert_eq!(
            count(&get(addr, "/meka/v1/sessions?project=").await.body),
            3
        );
        assert_eq!(
            count(&get(addr, "/meka/v1/sessions?parent=2").await.body),
            0
        );
        assert_eq!(
            count(
                &get(addr, "/meka/v1/sessions?include_children=true")
                    .await
                    .body
            ),
            3
        );
        // The one profile, and one directory no session records.
        assert_eq!(
            count(&get(addr, "/meka/v1/sessions?profile=codex").await.body),
            3
        );
        assert_eq!(
            count(&get(addr, "/meka/v1/sessions?profile=other").await.body),
            0
        );
        assert_eq!(
            ids(&get(addr, "/meka/v1/sessions?working_directory=/work")
                .await
                .body),
            ["1"]
        );
        assert_eq!(
            count(
                &get(addr, "/meka/v1/sessions?working_directory=/elsewhere")
                    .await
                    .body
            ),
            0
        );
        // Strictly after: 2 is the only one changed once 00:00:02 had passed.
        assert_eq!(
            ids(
                &get(addr, "/meka/v1/sessions?updated_since=2024-01-01T00:00:02Z")
                    .await
                    .body
            ),
            ["2"]
        );
        // The same instant written in +08:00, with the `+` percent-encoded in the query.
        assert_eq!(
            ids(&get(
                addr,
                "/meka/v1/sessions?updated_since=2024-01-01T08:00:02%2B08:00"
            )
            .await
            .body),
            ["2"]
        );
        for path in [
            "/meka/v1/sessions?updated_since=yesterday",
            "/meka/v1/sessions?limit=lots",
            "/meka/v1/sessions?pinned=maybe",
        ] {
            let answer = get(addr, path).await;
            assert_eq!(answer.status, 400, "{path}");
            assert_eq!(answer.content_type, "application/problem+json", "{path}");
            assert_eq!(answer.body["status"], 400, "{path}");
            assert!(
                answer.body["type"]
                    .as_str()
                    .unwrap()
                    .ends_with("invalid-request"),
                "{path}: {}",
                answer.body
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn detail_reads_one_session_and_refuses_the_rest() {
        let (root, sessions) = fixture("detail");
        let addr = serve(sessions).await;
        let one = get(addr, "/meka/v1/sessions/2").await;
        assert_eq!(one.status, 200);
        assert_eq!(one.content_type, "application/json");
        assert_row_shape(&one.body);
        assert_eq!(one.body["id"], "2");
        assert_eq!(one.body["title"], "Rust borrowing in practice");
        // Not resident: the live counts are omitted, as Meka omits them for a dormant session.
        assert!(one.body.get("inbox_pending").is_none());
        assert!(one.body.get("requests_pending").is_none());
        let oldest = get(addr, "/meka/v1/sessions/1").await;
        assert_eq!(oldest.body["working_directory"], "/work");
        for path in [
            "/meka/v1/sessions/99",
            "/meka/v1/sessions/0",
            "/meka/v1/sessions/two",
            "/meka/v1/sessions/18446744073709551616",
        ] {
            let answer = get(addr, path).await;
            assert_eq!(answer.status, 404, "{path}");
            assert_eq!(answer.content_type, "application/problem+json", "{path}");
            assert!(
                answer.body["type"].as_str().unwrap().ends_with("not-found"),
                "{path}: {}",
                answer.body
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_revision_still_being_prepared_is_not_visible() {
        let root = scratch("hidden");
        write_summary(&root, 2, "Not yet published", "Waiting.");
        write_meta(
            &root,
            2,
            "2024-01-01T00:00:02Z",
            "2024-01-01T00:00:02Z",
            None,
        );
        std::fs::write(root.join("sessions/2/pending"), b"{}").unwrap();
        let addr = serve(no_chat(root.clone())).await;
        let listed = get(addr, "/meka/v1/sessions").await;
        assert_eq!(ids(&listed.body), ["1"]);
        let detail = get(addr, "/meka/v1/sessions/2").await;
        assert_eq!(detail.status, 404);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_listing_never_opens_a_chat_but_reports_the_one_it_holds() {
        let root = scratch("live");
        write_summary(&root, 2, "Before the turn", "Nothing said yet.");
        write_meta(
            &root,
            2,
            "2024-01-01T00:00:02Z",
            "2024-01-01T00:00:02Z",
            None,
        );
        // This session's chat is the stub below; no Codex process is started.
        let sessions = Sessions::open(root.clone(), ticking, |_, _| Ok(())).unwrap();
        // Reading first must not start it.
        assert!(!sessions.session_info(2).unwrap().resident);
        let addr = serve(sessions.clone()).await;
        let dormant = get(addr, "/meka/v1/sessions/2").await;
        assert_eq!(dormant.body["turn_in_flight"], false);
        assert!(dormant.body.get("inbox_pending").is_none());

        let chat = sessions.chat(2).unwrap();
        for _ in 0..200 {
            if chat.view.borrow().status == Status::Working {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(chat.view.borrow().status == Status::Working);
        let live = get(addr, "/meka/v1/sessions/2").await;
        assert_eq!(live.status, 200);
        assert_eq!(live.body["turn_in_flight"], true);
        // The live first message is the title, its words collapsed; the live turn is counted.
        assert_eq!(live.body["title"], "hello there");
        assert_eq!(live.body["turn_count"], 1);
        assert_eq!(live.body["inbox_pending"], 0);
        assert_eq!(live.body["requests_pending"], 0);
        // The listing carries the live facts too, except the inbox count Meka reserves for detail.
        let listed = get(addr, "/meka/v1/sessions").await;
        let row = listed.body["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "2")
            .unwrap();
        assert_eq!(row["turn_in_flight"], true);
        assert_eq!(row["requests_pending"], 0);
        assert!(row.get("inbox_pending").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn opening_a_session_does_not_claim_a_change() {
        let root = scratch("restore");
        write_summary(&root, 2, "Said before", "The last words.");
        write_meta(
            &root,
            2,
            "2024-01-01T00:00:01Z",
            "2024-01-01T00:00:02Z",
            None,
        );
        let sessions = Sessions::open(root.clone(), restoring, |_, _| Ok(())).unwrap();
        let before = sessions.session_info(2).unwrap().metadata;
        let chat = sessions.chat(2).unwrap();
        for _ in 0..200 {
            if chat.view.borrow().status == Status::Ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Let the recorder observe the replayed thread.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let restored = sessions.session_info(2).unwrap().metadata;
        // The replay is what the summary already said, so the instant it names does not move.
        assert_eq!(restored.updated_at, before.updated_at);
        // The turn it counted is new information even though the words were not.
        assert_eq!(restored.turn_count, 1);
        // A later turn does move the instant.
        let (accepted, answer) = tokio::sync::oneshot::channel();
        chat.prompts
            .send(Prompt {
                model: None,
                text: "next words".into(),
                accepted,
            })
            .await
            .unwrap();
        answer.await.unwrap().unwrap();
        for _ in 0..200 {
            if sessions.session_info(2).unwrap().metadata.updated_at != before.updated_at {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let after = sessions.session_info(2).unwrap().metadata;
        assert_ne!(after.updated_at, before.updated_at);
        assert_eq!(after.turn_count, 2);
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A chat that opens with a thread already saying what the summary says, then answers one
    /// prompt, so a test can tell a replay from a new turn.
    fn restoring(_: PathBuf) -> Chat {
        Chat::start(Restoring)
    }

    struct Restoring;

    impl ChatAdapter for Restoring {
        fn name(&self) -> &'static str {
            "restoring"
        }

        async fn run(
            self,
            mut prompts: mpsc::Receiver<Prompt>,
            view: watch::Sender<Conversation>,
        ) -> anyhow::Result<()> {
            view.send_modify(|state| {
                state.messages.push(Message {
                    order: 0,
                    turn: "turn-1".into(),
                    role: "user",
                    text: "Said before".into(),
                    id: None,
                    image: None,
                });
                state.messages.push(Message {
                    order: 1,
                    turn: "turn-1".into(),
                    role: "assistant",
                    text: "The last words.".into(),
                    id: None,
                    image: None,
                });
                state.status = Status::Ready;
            });
            while let Some(prompt) = prompts.recv().await {
                let _ = prompt.accepted.send(Ok(()));
                view.send_modify(|state| {
                    state.status = Status::Working;
                    state.messages.push(Message {
                        order: 2,
                        turn: "turn-2".into(),
                        role: "user",
                        text: prompt.text.clone(),
                        id: None,
                        image: None,
                    });
                });
                view.send_modify(|state| state.status = Status::Ready);
            }
            Ok(())
        }
    }

    /// A chat that opens into a running turn and then waits, so a test can read the live facts
    /// without a provider process.
    fn ticking(_: PathBuf) -> Chat {
        Chat::start(Ticking)
    }

    struct Ticking;

    impl ChatAdapter for Ticking {
        fn name(&self) -> &'static str {
            "test"
        }

        async fn run(
            self,
            mut prompts: mpsc::Receiver<Prompt>,
            view: watch::Sender<Conversation>,
        ) -> anyhow::Result<()> {
            view.send_modify(|state| {
                state.status = Status::Working;
                state.messages.push(Message {
                    order: 0,
                    turn: "turn-1".into(),
                    role: "user",
                    text: "hello\nthere".into(),
                    id: None,
                    image: None,
                });
            });
            while prompts.recv().await.is_some() {}
            Ok(())
        }
    }

    #[test]
    fn metadata_is_recorded_for_new_sessions_and_derived_for_legacy_ones() {
        let root = scratch("meta");
        let sessions = no_chat(root.clone());
        let created = sessions.create(None).unwrap();
        let dir = root.join("sessions").join(created.id.to_string());
        let stored: Metadata =
            serde_json::from_slice(&std::fs::read(dir.join("meta.json")).unwrap()).unwrap();
        let info = sessions.session_info(created.id).unwrap();
        assert_eq!(stored.created_at, info.metadata.created_at);
        assert_eq!(stored.updated_at, info.metadata.updated_at);
        assert_eq!(stored.turn_count, 0);
        assert!(parse_rfc3339(&stored.created_at).is_some());
        assert_eq!(stored.working_directory, info.metadata.working_directory);

        // Reopening reads the record back rather than deriving another.
        drop(sessions);
        let reopened = no_chat(root.clone());
        let again = reopened.session_info(created.id).unwrap();
        assert_eq!(again.metadata.created_at, stored.created_at);
        assert_eq!(again.metadata.updated_at, stored.updated_at);
        drop(reopened);

        // A session with only summary.json: file times for the instants, and nothing invented.
        write_summary(&root, 9, "Legacy", "Said once.");
        let legacy = no_chat(root.clone());
        let info = legacy.session_info(9).unwrap();
        assert!(info.metadata.working_directory.is_none());
        assert_eq!(info.metadata.turn_count, 0);
        assert!(parse_rfc3339(&info.metadata.created_at).is_some());
        assert!(parse_rfc3339(&info.metadata.updated_at).is_some());
        drop(legacy);

        // A record an outside hand made unreadable is replaced, not carried to the wire.
        std::fs::write(
            root.join("sessions/9/meta.json"),
            br#"{"created_at":"yesterday","updated_at":"nope"}"#,
        )
        .unwrap();
        let fixed = no_chat(root.clone());
        let info = fixed.session_info(9).unwrap();
        assert!(parse_rfc3339(&info.metadata.created_at).is_some());
        assert!(parse_rfc3339(&info.metadata.updated_at).is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn page_size_follows_mekas_defaults_and_bounds() {
        assert_eq!(page_size(false, None), 50);
        assert_eq!(page_size(true, None), 20);
        for requested in [0, -1, i64::MIN] {
            assert_eq!(page_size(false, Some(requested)), 1, "{requested}");
            assert_eq!(page_size(true, Some(requested)), 1, "{requested}");
        }
        assert_eq!(page_size(false, Some(200)), 200);
        assert_eq!(page_size(false, Some(201)), 200);
        assert_eq!(page_size(true, Some(100)), 100);
        assert_eq!(page_size(true, Some(101)), 100);
    }

    #[test]
    fn cursors_are_opaque_and_versioned() {
        let encoded = encode_cursor(42);
        assert_eq!(decode_cursor(&encoded).unwrap(), 42);
        for bad in [
            "nonsense",
            "not a cursor",
            // `{"v":2,"id":42}`, `{"v":1,"id":"42"}`, and an unknown member.
            "eyJ2IjoyLCJpZCI6NDJ9",
            "eyJ2IjoxLCJpZCI6IjQyIn0",
            "eyJ2IjoxLCJpZCI6NDIsIngiOjF9",
        ] {
            assert!(decode_cursor(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn titles_and_excerpts_are_collapsed_and_cut() {
        assert_eq!(collapsed("  a\n\tb   c ", TITLE_LIMIT), "a b c");
        assert_eq!(
            collapsed(&"é".repeat(300), TITLE_LIMIT).chars().count(),
            200
        );
        let words = [String::from("borrowing")];
        assert_eq!(
            excerpt("first line\nsecond borrowing here\nthird", &words),
            Some(String::from("second borrowing here"))
        );
        assert_eq!(excerpt("nothing to see", &words), None);
    }
}
