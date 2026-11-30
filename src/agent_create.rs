//! Creating a chat and discovering profiles for Meka Studio's agent API.
//!
//! Studio opens a new conversation with `POST /meka/v1/sessions` and asks what it may run on
//! with `GET /meka/v1/profiles`. Local Misakas has one agent: the Codex adapter, which opens
//! every thread in Codex's read-only sandbox with `approvalPolicy: "never"`. Both routes
//! answer from that one fact.
//!
//! # What a create does
//!
//! `POST` calls [`Sessions::create`], so the session it answers for is a real native row: it
//! appears in `GET /api/sessions`, has its own directory under the state root, and resumes
//! from its saved Codex thread later. The answer is then read back through
//! [`Sessions::session_info`], so its instants, working directory and turn count are the
//! `meta.json` record that `agent_sessions.rs` lists and details—not a clock read here that
//! would disagree with it a second later. Nothing is invented, and a refused request creates
//! nothing. The Codex child is not started: the first turn starts it, so creating a chat
//! neither requires Codex to be signed in nor pays its startup cost.
//!
//! The adapter cannot change what the native harness fixes. `permission` is `read` (the
//! read-only sandbox), `approvals` is `false`, the one profile is `codex`, there is no project
//! store, and every session works in the server's own directory. A request that asks for
//! anything else is refused with a Meka-shaped `422` naming the field and the value it cannot
//! honor, rather than accepted and quietly ignored. Unknown fields are refused the same way.
//!
//! `capabilities` is the one field whose values are not stored: in Meka it declares what the
//! *client* can answer, and this adapter has nothing that would consult it yet (no permission
//! prompts, no elicitation, no reasoning events). It is still parsed, so an unknown flag or a
//! non-boolean value is refused, but the answer states the adapter's own capabilities, all
//! false, exactly as every `agent_sessions.rs` row does.
//!
//! # The response, shared with `agent_sessions.rs`
//!
//! Create and detail serialize the same native session record with the same response type.
//!
//! # Profiles
//!
//! There are no Meka accounts or `config.toml` profiles behind this adapter: the Codex CLI's
//! own login is the account. `GET /meka/v1/profiles` therefore answers the adapter's single
//! implicit profile, named as `agent_sessions.rs` names the profile every session runs on. Its
//! `backend` and `model` are omitted because the Codex child chooses them when a thread starts,
//! and discovery must not start one; `vision` is false because the native submission contract
//! carries text only, no images.

use crate::{
    agent_sessions::{SessionResponse, response},
    sessions::Sessions,
};
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;

/// The one profile a native session runs on, as `agent_sessions.rs` answers it.
const PROFILE: &str = "codex";

/// The account [`PROFILE`] names.
///
/// There is no Meka account store here, so the name says where the login lives: locally, in
/// the Codex CLI. The schema's `account` is required, and inventing provider credentials would
/// be worse than saying this.
const ACCOUNT: &str = "local";

/// The permission every native session reports, as the read-only sandbox and no other.
const PERMISSION: &str = "read";

/// Where a create problem points, as Meka's `instance` does.
const INSTANCE: &str = "/meka/v1/sessions";

/// The type every create problem carries. Meka's own server answers
/// `https://meka.bot/errors/invalid-body`; the identifier after `/errors/` is the contract.
const INVALID_BODY: &str = "https://meka.bot/errors/invalid-body";

/// The type a body over the serve limit carries, as Meka names it.
const REQUEST_TOO_LARGE: &str = "https://meka.bot/errors/request-too-large";

/// The type a failed native write carries. Upstream's own 500 type was not observed; the
/// adapter names this one rather than borrowing a documented kind that would mean something
/// else.
const INTERNAL: &str = "https://meka.bot/errors/internal";

pub fn routes() -> Router<Sessions> {
    Router::new()
        .route("/meka/v1/sessions", post(create_session))
        .route("/meka/v1/profiles", get(profiles))
}

/// The body of `POST /meka/v1/sessions`, as the schema names its fields.
///
/// Every field the schema documents is here so a client that sends one gets an answer about
/// it, and `deny_unknown_fields` makes a field this adapter has never heard of an explicit
/// `422` instead of a silent discard.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSessionRequest {
    /// Whether calls above the permission are submitted for approval. The adapter never asks.
    approvals: Option<bool>,
    /// What the client says it can answer. Parsed for shape; see the module docs.
    #[allow(dead_code)]
    capabilities: Option<CapabilitiesBody>,
    /// The permission to start in. Only `read` exists here.
    permission: Option<String>,
    /// The profile to run on. Only [`PROFILE`] exists here.
    profile: Option<String>,
    /// A project to open on. There is no project store here.
    project: Option<String>,
    /// An absolute directory. Every native session runs in the server's one workspace.
    working_directory: Option<String>,
}

/// The schema's `CapabilitiesBody`. Values are not stored; unknown flags are still refused.
///
/// The fields are deliberately unread: they describe the client, and the adapter's own answer
/// is fixed. Reading them would suggest this file stores what it has nowhere to keep.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct CapabilitiesBody {
    answers_prompts_on_return: Option<bool>,
    supports_elicitation: Option<bool>,
    supports_permission_prompts: Option<bool>,
    supports_reasoning_stream: Option<bool>,
}

impl CreateSessionRequest {
    /// The canonical workspace a session will be recorded in, once every field the adapter
    /// cannot honor has been refused. A refusal leaves the session store untouched.
    fn validate(&self) -> Result<String, Problem> {
        let workspace = workspace()?;
        if let Some(permission) = self.permission.as_deref()
            && permission != PERMISSION
        {
            return Err(Problem::invalid(format!(
                "invalid `permission` value: '{permission}' is not available here. Every \
                 session runs in Codex's read-only sandbox, which is '{PERMISSION}'; 'none' \
                 offers less and 'workspace' and 'unrestricted' more."
            )));
        }
        if let Some(true) = self.approvals {
            return Err(Problem::invalid(
                "unsupported `approvals` value: true. Every session runs with Codex's approval \
                 policy 'never', so a call is never submitted for approval; only false is \
                 available.",
            ));
        }
        if let Some(profile) = self.profile.as_deref()
            && profile != PROFILE
        {
            return Err(Problem::invalid(format!(
                "invalid `profile` value: '{profile}' is not configured here. This adapter's \
                 one profile is '{PROFILE}', as GET /meka/v1/profiles answers."
            )));
        }
        if let Some(project) = self.project.as_deref()
            && !project.is_empty()
        {
            return Err(Problem::invalid(format!(
                "unsupported `project` value: '{project}'. This adapter has no project store, \
                 so only \"\" (no project) is available."
            )));
        }
        if let Some(asked) = self.working_directory.as_deref() {
            if asked.is_empty() || !Path::new(asked).is_absolute() {
                return Err(Problem::invalid(format!(
                    "invalid `working_directory` value: '{asked}' is not an absolute path. Every \
                     native session runs in the server's workspace, '{workspace}'."
                )));
            }
            if canonical_or_literal(asked) != workspace {
                return Err(Problem::invalid(format!(
                    "unsupported `working_directory` value: '{asked}'. Every native session \
                     runs in the server's workspace, '{workspace}'; a session cannot choose \
                     another directory."
                )));
            }
        }
        Ok(workspace)
    }
}

/// Creates `session` in the native store and answers the schema's `SessionResponse`.
async fn create_session(
    State(sessions): State<Sessions>,
    body: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionResponse>), Problem> {
    let Json(request) = body.map_err(rejected_body)?;
    request.validate()?;
    let summary = sessions.create(None).map_err(|error| {
        // The store may have refused before or during the rename; a session that did not
        // finish is not reported, and the next create uses a fresh id.
        Problem::internal(format!(
            "Misakas could not open a native session: {error}. Its state directory may be \
             missing or unwritable."
        ))
    })?;
    // Read back the record the native store wrote, so these instants and this directory are
    // the ones `agent_sessions.rs` lists and details. The row is visible and not live yet.
    let info = sessions.session_info(summary.id).ok_or_else(|| {
        Problem::internal(
            "Misakas opened a native session but could not read its record back; its state \
             directory may have changed while the request ran.",
        )
    })?;
    Ok((StatusCode::CREATED, Json(response(&info, true))))
}

/// `GET /meka/v1/profiles`: the adapter's one implicit profile.
async fn profiles() -> Json<ProfilesResponse> {
    Json(ProfilesResponse {
        profiles: vec![ProfileView {
            account: ACCOUNT,
            backend: None,
            default: true,
            fallbacks: None,
            model: None,
            name: PROFILE,
            vision: false,
        }],
    })
}

/// A profile as `GET /meka/v1/profiles` answers with, the schema's `ProfileView`.
///
/// `backend`, `model` and `fallbacks` are omitted: the Codex child chooses its backend and
/// model when a thread starts, and nothing here names fallbacks.
#[derive(Debug, Serialize)]
struct ProfileView {
    /// [`ACCOUNT`].
    account: &'static str,
    /// The account's backend. Omitted: no Meka account is configured; the Codex login decides.
    #[serde(skip_serializing_if = "Option::is_none")]
    backend: Option<&'static str>,
    /// Whether a session that names no profile gets this one. It is the only one.
    default: bool,
    /// The profiles a turn falls back to. Omitted: nothing here falls back.
    #[serde(skip_serializing_if = "Option::is_none")]
    fallbacks: Option<Vec<String>>,
    /// The model. Omitted: the Codex child chooses it when a thread starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'static str>,
    /// [`PROFILE`].
    name: &'static str,
    /// `false`: the native submission contract carries text only.
    vision: bool,
}

/// What `GET /meka/v1/profiles` answers, the schema's `ProfilesResponse`.
#[derive(Debug, Serialize)]
struct ProfilesResponse {
    profiles: Vec<ProfileView>,
}

/// The canonical directory a new session records: the server's own.
fn workspace() -> Result<String, Problem> {
    let dir = std::env::current_dir().map_err(|error| {
        Problem::internal(format!(
            "Misakas cannot read its own working directory: {error}."
        ))
    })?;
    Ok(std::fs::canonicalize(&dir)
        .unwrap_or(dir)
        .to_string_lossy()
        .into_owned())
}

/// `asked` in the spelling a session records, when it can be canonicalized; the literal string
/// otherwise, so a directory that no longer exists still compares as what it was.
fn canonical_or_literal(asked: &str) -> String {
    std::fs::canonicalize(asked)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| asked.to_owned())
}

/// A problem as Meka's agent API answers one: `application/problem+json`, a `meka.bot` type.
///
/// The `type` path is the contract Studio's `ApiError::is` reads, and `invalid-body` is the
/// kind upstream answers a create body that cannot be honored with. Upstream was checked
/// against a live Meka 0.96.2: it answers `400` for unparseable JSON and `422` for a field it
/// refuses, both as `https://meka.bot/errors/invalid-body`.
#[derive(Debug)]
struct Problem {
    status: StatusCode,
    /// The full `type` URI, which Studio reads the identifier after `/errors/` from.
    kind: &'static str,
    title: &'static str,
    detail: String,
}

impl Problem {
    /// A `422`, as upstream answers an invalid `permission` or another bad body field.
    fn invalid(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            kind: INVALID_BODY,
            title: "Invalid request body",
            detail: detail.into(),
        }
    }

    /// A `500` for a native store that could not do what the request asked.
    fn internal(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            kind: INTERNAL,
            title: "Internal server error",
            detail: detail.into(),
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let body = json!({
            "type": self.kind,
            "title": self.title,
            "status": self.status.as_u16(),
            "detail": self.detail,
            "instance": INSTANCE,
        });
        let mut response = (self.status, Json(body)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

/// A body axum could not read, as the problem Meka answers with: a syntax error is `400`, an
/// unreadable field `422`, a wrong content type `415`, and more than the body limit `413`.
fn rejected_body(rejection: JsonRejection) -> Problem {
    let status = rejection.status();
    let detail = rejection.body_text();
    match status {
        StatusCode::PAYLOAD_TOO_LARGE => Problem {
            status,
            kind: REQUEST_TOO_LARGE,
            title: "Request body too large",
            detail,
        },
        StatusCode::UNSUPPORTED_MEDIA_TYPE => Problem {
            status,
            kind: INVALID_BODY,
            title: "Invalid request body",
            detail: "Expected a JSON body with `Content-Type: application/json`.".to_owned(),
        },
        StatusCode::BAD_REQUEST => Problem {
            status,
            kind: INVALID_BODY,
            title: "Invalid request body",
            detail,
        },
        _ => Problem::invalid(detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    fn temp_dir(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "misakas-agent-create-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A native store with session 1 alone; starting a Codex child here is a bug.
    fn sessions(name: &str) -> (Sessions, PathBuf) {
        let dir = temp_dir(name);
        let sessions = Sessions::open(
            dir.clone(),
            |_| unreachable!("creating a session must not start a chat"),
            |_, _| Ok(()),
        )
        .unwrap();
        (sessions, dir)
    }

    fn submitted(
        request: CreateSessionRequest,
    ) -> Result<Json<CreateSessionRequest>, JsonRejection> {
        Ok(Json(request))
    }

    /// `value` as a request body, typed as `T`, so a test can name the field it varies.
    fn typed<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn creation_opens_a_native_session_and_answers_the_schema() {
        let (sessions, dir) = sessions("created");
        let (status, Json(session)) = create_session(
            State(sessions.clone()),
            submitted(CreateSessionRequest::default()),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::CREATED);

        let row = serde_json::to_value(session).unwrap();
        let number = row["id"].as_str().unwrap().parse().unwrap();
        let info = sessions.session_info(number).expect("native record");
        assert_eq!(row["title"], "New chat");
        assert_eq!(row["created_at"], info.metadata.created_at);
        assert_eq!(row["working_directory"], workspace().unwrap());
        assert_eq!(row, serde_json::to_value(response(&info, true)).unwrap());
        assert_eq!(sessions.list().len(), 2, "session 1 and the new row");
        assert!(
            sessions.list().iter().any(|row| row.id == number),
            "the native list holds the new row"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn creation_accepts_every_value_the_adapter_does_honor() {
        let (sessions, dir) = sessions("accepted");
        let request = typed(serde_json::json!({
            "approvals": false,
            "capabilities": {
                "answers_prompts_on_return": true,
                "supports_elicitation": true,
                "supports_permission_prompts": true,
                "supports_reasoning_stream": true
            },
            "permission": "read",
            "profile": PROFILE,
            "project": "",
            // A trailing slash names the same folder; the record keeps the canonical spelling.
            "working_directory": format!("{}/", workspace().unwrap())
        }));
        let (status, Json(session)) = create_session(State(sessions.clone()), submitted(request))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::CREATED);
        // The client's declarations cannot add abilities the adapter lacks.
        let row = serde_json::to_value(session).unwrap();
        assert!(
            row["capabilities"]
                .as_object()
                .unwrap()
                .values()
                .all(|v| v == false)
        );
        assert_eq!(row["permission"], PERMISSION);
        assert_eq!(sessions.list().len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn creation_refuses_what_the_adapter_cannot_honor_and_creates_nothing() {
        let (sessions, dir) = sessions("refused");
        let cases = [
            (serde_json::json!({"permission": "none"}), "permission"),
            (serde_json::json!({"permission": "workspace"}), "permission"),
            (
                serde_json::json!({"permission": "unrestricted"}),
                "permission",
            ),
            (serde_json::json!({"approvals": true}), "approvals"),
            (serde_json::json!({"profile": "deepseek"}), "profile"),
            (serde_json::json!({"profile": ""}), "profile"),
            (serde_json::json!({"project": "meka"}), "project"),
            (
                serde_json::json!({"working_directory": "/"}),
                "working_directory",
            ),
            (
                serde_json::json!({"working_directory": "relative"}),
                "working_directory",
            ),
            (
                serde_json::json!({"working_directory": ""}),
                "working_directory",
            ),
        ];
        for (value, field) in cases {
            let problem = create_session(State(sessions.clone()), submitted(typed(value)))
                .await
                .unwrap_err();
            assert_eq!(problem.status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
            assert!(
                problem.detail.contains(field),
                "{field}: {}",
                problem.detail
            );
        }
        assert_eq!(
            sessions.list().len(),
            1,
            "a refused create must not leave a native row"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_failing_native_store_is_an_internal_problem() {
        let (sessions, dir) = sessions("broken");
        std::fs::remove_dir_all(&dir).unwrap();
        let problem = create_session(State(sessions), submitted(CreateSessionRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(problem.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(problem.kind, INTERNAL);
        assert!(
            problem.detail.contains("native session"),
            "{}",
            problem.detail
        );
    }

    #[tokio::test]
    async fn problems_are_meka_problems() {
        let response = Problem::invalid("bad field").into_response();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["type"], INVALID_BODY);
        assert_eq!(body["title"], "Invalid request body");
        assert_eq!(body["status"], 422);
        assert_eq!(body["detail"], "bad field");
        assert_eq!(body["instance"], INSTANCE);
    }

    #[tokio::test]
    async fn profiles_are_the_adapters_one_implicit_profile() {
        let Json(response) = profiles().await;
        assert_eq!(response.profiles.len(), 1);
        let profile = &response.profiles[0];
        assert_eq!(profile.name, PROFILE);
        assert_eq!(profile.account, ACCOUNT);
        assert!(profile.default);
        assert!(!profile.vision);
        let value = serde_json::to_value(&response).unwrap();
        // `backend` and `model` are omitted, not nulled: nothing chose them yet.
        assert!(value["profiles"][0].get("backend").is_none());
        assert!(value["profiles"][0].get("model").is_none());
        assert!(value["profiles"][0].get("fallbacks").is_none());
    }

    #[tokio::test]
    async fn the_routes_answer_over_http_and_refuse_bad_bodies_as_problems() {
        let (sessions, dir) = sessions("http");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, routes().with_state(sessions))
                .await
                .unwrap();
        });

        let (status, content_type, body) =
            request(addr, "GET", "/meka/v1/profiles", None, "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            content_type.starts_with("application/json"),
            "{content_type}"
        );
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["profiles"][0]["name"], PROFILE);
        assert_eq!(body["profiles"][0]["default"], true);
        assert_eq!(body["profiles"][0]["vision"], false);

        let (status, _, body) = request(
            addr,
            "POST",
            "/meka/v1/sessions",
            Some("application/json"),
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let session: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = session["id"].as_str().unwrap();
        assert!(id.parse::<u64>().is_ok(), "{id}");
        assert_eq!(session["permission"], PERMISSION);
        assert_eq!(session["approvals"], false);
        assert_eq!(session["profile"], PROFILE);
        assert_eq!(session["project"], "");
        assert_eq!(session["turn_count"], 0);
        assert_eq!(session["turn_in_flight"], false);
        assert_eq!(session["capabilities"]["supports_reasoning_stream"], false);
        assert!(session.get("inbox_pending").is_none());
        assert!(session.get("requests_pending").is_none());

        let (status, content_type, body) = request(
            addr,
            "POST",
            "/meka/v1/sessions",
            Some("application/json"),
            r#"{"bogus":1}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(content_type, "application/problem+json");
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["type"], INVALID_BODY);
        assert_eq!(problem["title"], "Invalid request body");
        assert_eq!(problem["status"], 422);
        assert_eq!(problem["instance"], INSTANCE);
        assert!(
            problem["detail"].as_str().unwrap().contains("bogus"),
            "{}",
            problem["detail"]
        );

        let (status, content_type, _) =
            request(addr, "POST", "/meka/v1/sessions", None, "{}").await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(content_type, "application/problem+json");

        let (status, _, body) = request(
            addr,
            "POST",
            "/meka/v1/sessions",
            Some("application/json"),
            "{",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["type"], INVALID_BODY);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_a_request_too_large_problem() {
        let (sessions, dir) = sessions("large");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = routes()
            .layer(axum::extract::DefaultBodyLimit::max(1))
            .with_state(sessions.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (status, content_type, body) = request(
            addr,
            "POST",
            "/meka/v1/sessions",
            Some("application/json"),
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(content_type, "application/problem+json");
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["type"], REQUEST_TOO_LARGE);
        assert_eq!(problem["title"], "Request body too large");
        assert_eq!(problem["status"], 413);
        assert_eq!(
            sessions.list().len(),
            1,
            "a body refused for its size creates nothing"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// One request, read to the end; `body` is written as UTF-8 with its length.
    async fn request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        body: &str,
    ) -> (StatusCode, String, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut request =
            format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if let Some(content_type) = content_type {
            request.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        request.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            stream.read_to_end(&mut bytes),
        )
        .await
        .unwrap()
        .unwrap();
        let response = String::from_utf8(bytes).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let content_type = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-type")
                    .then(|| value.trim().to_ascii_lowercase())
            })
            .unwrap_or_default();
        (status, content_type, body.as_bytes().to_vec())
    }
}
