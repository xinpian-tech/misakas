//! Studio gateway status and push capability discovery for local Misakas.
//!
//! Studio asks `/api/status` how this host and the agent behind it stand, and `/api/push`
//! whether it can send push notifications. Local Misakas serves Studio from the process that
//! runs its agent: there is no separate Meka server to check, no Meka release is supported, and
//! neither terminals nor Web Push are implemented. These answers say so rather than borrowing
//! Meka Studio's versions or capabilities. Merge these routes inside `local_only`.
use crate::sessions::Sessions;
use axum::{Json, Router, extract::Query, routing::get};
use serde::Deserialize;
use serde_json::{Value, json};

pub fn routes() -> Router<Sessions> {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/push", get(push_state))
}

/// Studio's `?check=` asks for another look at Meka before answering.
///
/// There is no Meka server to look at, so the answer cannot change. The query is still parsed so
/// a malformed value is refused as Meka Studio refuses it.
#[derive(Deserialize)]
struct CheckQuery {
    #[allow(dead_code)]
    check: Option<bool>,
}

/// How this Studio host and the agent behind it stand.
async fn status(Query(_query): Query<CheckQuery>) -> Json<Value> {
    Json(json!({
        // Identify the adapter. This is not Meka Studio, and its version is not Meka's.
        "version": concat!("misakas-", env!("CARGO_PKG_VERSION")),
        "meka": {
            // The agent runs in this process; no Meka server is configured, so none is checked.
            "reachable": false,
            "version": null,
            "supported": false,
            "verified": false,
            "error": "No Meka server is configured: Misakas runs its agent in this process, so \
                      there is nothing to check.",
            "checked_at": null,
        },
        // Studio requires a minimum and a verified list. Local Misakas supports no Meka server
        // release, and upstream's minimum must not be borrowed to imply that it does.
        "versions": {"minimum": "", "verified": []},
        "features": {
            // Neither a terminal backend nor Web Push is implemented.
            "terminal": false,
            "push": false,
        },
    }))
}

/// Whether push notifications work, and whether this device receives them.
async fn push_state() -> Json<Value> {
    Json(json!({
        // No VAPID key pair and no sender exist, and no subscription is kept for this device.
        "enabled": false,
        "public_key": "",
        "subscribed": false,
        "endpoint": null,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn status_identifies_misakas_and_does_not_claim_meka() {
        let Json(view) = status(Query(CheckQuery { check: None })).await;
        assert_eq!(
            view["version"],
            concat!("misakas-", env!("CARGO_PKG_VERSION"))
        );
        let meka = &view["meka"];
        assert_eq!(meka["reachable"], false);
        assert!(meka["version"].is_null());
        assert_eq!(meka["supported"], false);
        assert_eq!(meka["verified"], false);
        assert_eq!(
            meka["error"],
            "No Meka server is configured: Misakas runs its agent in this process, so there is \
             nothing to check."
        );
        assert!(meka["checked_at"].is_null());
        // No Meka release is supported; upstream's minimum is not borrowed.
        assert_eq!(view["versions"], json!({"minimum": "", "verified": []}));
        assert_eq!(view["features"], json!({"terminal": false, "push": false}));
    }

    #[tokio::test]
    async fn check_is_accepted_although_nothing_changes() {
        let Json(checked) = status(Query(CheckQuery { check: Some(true) })).await;
        let Json(unchecked) = status(Query(CheckQuery { check: None })).await;
        assert_eq!(checked, unchecked);
    }

    #[tokio::test]
    async fn push_state_offers_no_key_or_subscription() {
        let Json(state) = push_state().await;
        assert_eq!(
            state,
            json!({
                "enabled": false,
                "public_key": "",
                "subscribed": false,
                "endpoint": null,
            })
        );
    }

    /// Answers `GET path` through a served router: the routes and the state they need are what this
    /// test covers, and no HTTP client is a dependency.
    async fn request(addr: std::net::SocketAddr, path: &str) -> Value {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_end(&mut bytes),
        )
        .await
        .unwrap()
        .unwrap();
        let response = String::from_utf8(bytes).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        serde_json::from_str(body).unwrap()
    }

    #[tokio::test]
    async fn routes_serve_status_and_push_discovery() {
        let dir = std::env::temp_dir().join(format!(
            "misakas-studio-status-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sessions = Sessions::open(
            dir.clone(),
            |_| unreachable!("this test opens no chat"),
            |_, _| Ok(()),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, routes().with_state(sessions))
                .await
                .unwrap();
        });
        let status = request(addr, "/api/status").await;
        assert_eq!(
            status["features"],
            json!({"terminal": false, "push": false})
        );
        let push = request(addr, "/api/push").await;
        assert_eq!(push["enabled"], false);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
