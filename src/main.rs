mod agent_create;
mod agent_history;
mod agent_sessions;
mod chat;
mod codex;
mod postgres;
mod sessions;
mod studio_account;
mod studio_core;
mod studio_feeds;
mod studio_files;
mod studio_gateway;
mod studio_git;
mod studio_status;
mod submission;

use anyhow::Result;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{any, get, post},
};
use serde::Deserialize;
use sessions::{Sessions, Summary};
use std::{convert::Infallible, net::SocketAddr, path::PathBuf};
use tokio::io::AsyncReadExt;
use tokio_stream::{Stream, StreamExt, wrappers::WatchStream};
use tower_http::services::{ServeDir, ServeFile};

async fn local_only(State(addr): State<SocketAddr>, request: Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let ip_host = match addr.ip() {
        std::net::IpAddr::V4(ip) => ip.to_string(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
    };
    let allowed = [ip_host.as_str(), "localhost"].iter().any(|name| {
        host == format!("{name}:{}", addr.port()) || (addr.port() == 80 && host == *name)
    });
    if !allowed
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

async fn read_image(path: PathBuf) -> Result<axum::body::Bytes, StatusCode> {
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !metadata.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }
    if metadata.len() > chat::IMAGE_LIMIT as u64 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let mut bytes = Vec::new();
    file.take(chat::IMAGE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if bytes.len() > chat::IMAGE_LIMIT {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    Ok(bytes.into())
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
    let bytes = read_image(path).await?;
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
        if !path.starts_with(workspace) {
            let root = image.extra_root.ok_or(StatusCode::NOT_FOUND)?;
            let root = tokio::fs::canonicalize(root)
                .await
                .map_err(|_| StatusCode::NOT_FOUND)?;
            if !path.starts_with(root) {
                return Err(StatusCode::NOT_FOUND);
            }
        }
        read_image(path).await?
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
    let snapshots = chat.snapshots();
    let events = WatchStream::new(snapshots).map(move |snapshot| {
        let _lease = &chat.prompts;
        Ok(Event::default().data(snapshot))
    });
    Ok(Sse::new(events).keep_alive(KeepAlive::default()))
}

async fn api_not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

#[tokio::main]
async fn main() -> Result<()> {
    let addr: SocketAddr = std::env::var("MISAKAS_LISTEN_ADDR")
        .or_else(|error| match error {
            std::env::VarError::NotPresent => Ok("127.0.0.1:8787".to_owned()),
            other => Err(other),
        })?
        .parse()
        .map_err(|_| anyhow::anyhow!("MISAKAS_LISTEN_ADDR must be an IP address and port"))?;
    let allow_non_loopback = std::env::var("MISAKAS_FEDERATION_ALLOW_NON_LOOPBACK")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if !allow_non_loopback {
        anyhow::ensure!(
            addr.ip().is_loopback(),
            "MISAKAS_LISTEN_ADDR requires a loopback address"
        );
    }
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let addr = listener.local_addr()?;
    let dir = std::env::var_os("MISAKAS_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| ".misakas".into());
    let mut sessions = Sessions::open(
        dir.clone(),
        |state_dir| chat::Chat::start(codex::Codex { state_dir }),
        codex::prepare_branch,
    )?;
    let mut fed_router: Option<Router> = None;
    if let Some(url) = std::env::var_os("MISAKAS_DATABASE_URL") {
        let url = url
            .into_string()
            .map_err(|_| anyhow::anyhow!("Invalid MISAKAS_DATABASE_URL"))?;
        let instance = std::env::var("MISAKAS_INSTANCE_ID").unwrap_or_else(|_| "local".into());
        sessions.journal = Some(postgres::PromptJournal::open(&url, instance.clone()).await?);

        let site_id = std::env::var("MISAKAS_SITE_ID").unwrap_or(instance);
        let endpoint = std::env::var("MISAKAS_SITE_ENDPOINT")
            .unwrap_or_else(|_| format!("http://{addr}"));
        let mut fed_cfg = misakas::federation::SiteConfig::new(site_id.clone(), endpoint, url);
        fed_cfg.key_path = Some(dir.join("site-ed25519.key"));
        fed_cfg.shared_directory_url = std::env::var("MISAKAS_DIRECTORY_URL").ok();
        fed_cfg.worker_token = std::env::var("MISAKAS_WORKER_TOKEN").ok();
        fed_cfg.auto_compact_max_turns = std::env::var("MISAKAS_AUTO_COMPACT_MAX_TURNS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok());
        fed_cfg.auto_compact_max_chars = std::env::var("MISAKAS_AUTO_COMPACT_MAX_CHARS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok());
        let engine = misakas::federation::FederationEngine::open(fed_cfg).await?;
        let _ = engine
            .ensure_human_user("local", "local", "local", "Local Human")
            .await;
        if let Ok(studio_conv) = misakas::federation::types::Address::new("studio", &site_id) {
            let _ = engine
                .register_correspondent(
                    &studio_conv,
                    misakas::federation::types::CorrespondentKind::Conversation,
                    "Default local Studio conversation",
                    serde_json::json!({ "studio": true }),
                    false,
                    false,
                )
                .await;
        }
        let _bg = engine.spawn_background_tasks();
        eprintln!(
            "Misakas federation site '{}' enabled (pubkey: {})",
            engine.site_id(),
            engine.public_key_b64()
        );
        fed_router = Some(
            misakas::federation::http::routes(engine)
                .layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        );
    }
    submission::recover_branches(&sessions);
    let idle_sessions = sessions.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            idle_sessions.reap_idle(std::time::Duration::from_secs(300));
        }
    });
    let studio_dist = std::env::var_os("MISAKAS_STUDIO_DIST")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("studio/dist"));
    let studio_index = studio_dist.join("index.html");
    if !studio_index.is_file() {
        eprintln!(
            "warning: Studio build missing at {}; run `npm run build` in studio/",
            studio_index.display()
        );
    }
    let studio = ServeDir::new(&studio_dist).fallback(ServeFile::new(studio_index));
    let studio_app = Router::new()
        .merge(studio_gateway::routes(dir))
        .merge(studio_core::routes())
        .merge(agent_sessions::routes())
        .merge(agent_create::routes())
        .merge(agent_history::routes())
        .merge(studio_feeds::routes())
        .merge(studio_files::routes())
        .merge(studio_git::routes())
        .merge(studio_status::routes())
        .merge(studio_account::routes())
        .route("/api", any(api_not_found))
        .route("/api/", any(api_not_found))
        .route("/api/{*path}", any(api_not_found))
        .route("/meka", any(api_not_found))
        .route("/meka/", any(api_not_found))
        .route("/meka/{*path}", any(api_not_found))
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
        .route("/api/messages", post(submission::submit))
        .fallback_service(studio)
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(middleware::from_fn_with_state(addr, local_only))
        .with_state(sessions);
    let app = match fed_router {
        Some(fed) => Router::new().merge(fed).merge(studio_app),
        None => studio_app,
    };
    eprintln!("Misakas is listening at http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[tokio::test]
    async fn oversized_file_is_rejected_before_reading() {
        let path = std::env::temp_dir().join(format!("misakas-large-image-{}", std::process::id()));
        let file = std::fs::File::create_new(&path).unwrap();
        file.set_len(chat::IMAGE_LIMIT as u64 + 1).unwrap();
        assert_eq!(
            read_image(path.clone()).await.unwrap_err(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn serves_workspace_images_only() {
        let image = |path: &str| workspace_image(Query(ImagePath { path: path.into() }));
        let response = image("studio/public/meka-192.png").await.unwrap();
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(
            image("Cargo.toml").await.unwrap_err(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(image("..").await.unwrap_err(), StatusCode::NOT_FOUND);
    }
}
