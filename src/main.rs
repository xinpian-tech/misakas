mod chat;
mod codex;
mod sessions;

use anyhow::Result;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use chat::Prompt;
use serde::Deserialize;
use sessions::{Sessions, Summary};
use std::{convert::Infallible, path::PathBuf};
use tokio::sync::oneshot;
use tokio_stream::{Stream, StreamExt, wrappers::WatchStream};

async fn local_only(request: Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if !(host == "localhost:8787" || host == "127.0.0.1:8787")
        || request
            .headers()
            .get(header::ORIGIN)
            .is_some_and(|v| v.as_bytes() != format!("http://{host}").as_bytes())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert("x-frame-options", HeaderValue::from_static("DENY"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
struct ImagePath {
    path: PathBuf,
}

async fn workspace_image(Query(image): Query<ImagePath>) -> Result<Response, StatusCode> {
    let root = std::env::current_dir().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let path = tokio::fs::canonicalize(root.join(image.path))
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !path.starts_with(&root) {
        return Err(StatusCode::NOT_FOUND);
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        _ => return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    };
    if !tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()) {
        return Err(StatusCode::NOT_FOUND);
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "sandbox; default-src 'none'; style-src 'unsafe-inline'",
            ),
            (
                header::HeaderName::from_static("cross-origin-resource-policy"),
                "same-origin",
            ),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
struct GeneratedImageQuery {
    session: u64,
    item: String,
}

async fn generated_image(
    State(sessions): State<Sessions>,
    Query(query): Query<GeneratedImageQuery>,
) -> Result<Response, StatusCode> {
    let chat = sessions.chat(query.session).ok_or(StatusCode::NOT_FOUND)?;
    let image = chat
        .view
        .borrow()
        .messages
        .iter()
        .find(|m| m.id.as_deref() == Some(&query.item) && m.image.is_some())
        .and_then(|m| m.image.clone())
        .ok_or(StatusCode::NOT_FOUND)?;
    let bytes = if let Some(bytes) = image.bytes {
        bytes
    } else {
        let path = tokio::fs::canonicalize(image.path.ok_or(StatusCode::NOT_FOUND)?)
            .await
            .map_err(|_| StatusCode::NOT_FOUND)?;
        let workspace = std::env::current_dir().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let codex_home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".codex")));
        if !path.starts_with(workspace) {
            let root = codex_home
                .ok_or(StatusCode::NOT_FOUND)?
                .join("generated_images");
            let root = tokio::fs::canonicalize(root)
                .await
                .map_err(|_| StatusCode::NOT_FOUND)?;
            if !path.starts_with(root) {
                return Err(StatusCode::NOT_FOUND);
            }
        }
        tokio::fs::read(path)
            .await
            .map_err(|_| StatusCode::NOT_FOUND)?
            .into()
    };
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    };
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
struct Session {
    session: Option<u64>,
}
async fn events(
    State(sessions): State<Sessions>,
    Query(query): Query<Session>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let chat = sessions
        .chat(query.session.unwrap_or(1))
        .ok_or(StatusCode::NOT_FOUND)?;
    let events = WatchStream::new(chat.view).map(|view| {
        Ok(Event::default()
            .json_data(view)
            .expect("serializable conversation"))
    });
    Ok(Sse::new(events).keep_alive(KeepAlive::default()))
}

#[derive(Deserialize)]
struct Input {
    model: Option<String>,
    edit_turn: Option<String>,
    text: String,
}

async fn submit(
    State(sessions): State<Sessions>,
    Query(query): Query<Session>,
    Json(input): Json<Input>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let text = input.text.trim();
    if text.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Enter a message".into()));
    }
    let mut id = query.session.unwrap_or(1);
    if let Some(turn) = &input.edit_turn {
        id = sessions
            .create(Some((id, turn)))
            .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?
            .id;
    }
    let chat = sessions
        .chat(id)
        .ok_or((StatusCode::NOT_FOUND, "Unknown chat".into()))?;
    if input.edit_turn.is_some() {
        let mut view = chat.view.clone();
        view.wait_for(|s| s.status != chat::Status::Connecting)
            .await
            .map_err(|_| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Adapter disconnected".into(),
                )
            })?;
        if view.borrow().status == chat::Status::Offline {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                view.borrow().error.clone().unwrap_or_default(),
            ));
        }
    }
    let (accepted, reply) = oneshot::channel();
    chat.prompts
        .try_send(Prompt {
            text: text.into(),
            model: input.model,
            accepted,
        })
        .map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Adapter unavailable or busy".into(),
            )
        })?;
    reply
        .await
        .map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Adapter disconnected during submission".into(),
            )
        })?
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok((StatusCode::ACCEPTED, [("x-session-id", id.to_string())]))
}

#[tokio::main]
async fn main() -> Result<()> {
    let addr = "127.0.0.1:8787";
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let dir = std::env::var_os("MISAKAS_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| ".misakas".into());
    let sessions = Sessions::open(dir, |state_dir| {
        chat::Chat::start(codex::Codex { state_dir })
    })?;
    let app = Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../web/index.html")) }),
        )
        .route(
            "/markdown-it.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    concat!(
                        "/*\n",
                        include_str!(concat!(env!("MISAKAS_MARKDOWN_IT"), "/LICENSE")),
                        "\n*/\n",
                        include_str!(concat!(
                            env!("MISAKAS_MARKDOWN_IT"),
                            "/dist/browser/markdown-it.umd.min.js"
                        ))
                    ),
                )
            }),
        )
        .route(
            "/motion.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!(concat!(env!("OUT_DIR"), "/motion.js")),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!(concat!(env!("OUT_DIR"), "/app.js")),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css")],
                    include_str!("../web/style.css"),
                )
            }),
        )
        .route(
            "/openai.svg",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/svg+xml")],
                    include_str!("../web/openai.svg"),
                )
            }),
        )
        .route(
            "/api/sessions",
            get(|State(s): State<Sessions>| async move { Json(s.list()) }).post(
                |State(s): State<Sessions>| async move {
                    s.create(None)
                        .map(Json::<Summary>)
                        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
                },
            ),
        )
        .route("/api/generated-image", get(generated_image))
        .route("/api/images", get(workspace_image))
        .route("/api/events", get(events))
        .route("/api/messages", post(submit))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(middleware::from_fn(local_only))
        .with_state(sessions);
    eprintln!("Misakas is listening at http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[tokio::test]
    async fn serves_workspace_images_only() {
        let image = |path: &str| workspace_image(Query(ImagePath { path: path.into() }));
        let response = image("web/openai.svg").await.unwrap();
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert_eq!(
            image("Cargo.toml").await.unwrap_err(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(image("..").await.unwrap_err(), StatusCode::NOT_FOUND);
    }
}
