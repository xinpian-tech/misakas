//! Read-only discovery for the local Studio adapter. Merge inside `local_only`.
use crate::sessions::Sessions;
use axum::{Json, Router, routing::get};
use serde_json::{Value, json};

pub fn routes() -> Router<Sessions> {
    Router::new().route("/meka/v1/info", get(info)).route(
        "/meka/v1/health/live",
        get(|| async { Json(json!({"status": "ok"})) }),
    )
}

async fn info() -> Json<Value> {
    Json(json!({
        // Studio checks this before using the rest of the API. Identify the
        // adapter; do not borrow the minimum supported Meka server version.
        "version": concat!("misakas-", env!("CARGO_PKG_VERSION")),
        "scopes": [],
        "default_permission": "none",
        "enabled_permissions": [],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn discovery_identifies_adapter_without_granting_scopes() {
        let _router: Router<Sessions> = routes();
        let Json(body) = info().await;
        assert_eq!(
            body["version"],
            format!("misakas-{}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(body["scopes"], json!([]));
        assert_eq!(body["default_permission"], "none");
        assert_eq!(body["enabled_permissions"], json!([]));
        assert!(body.get("default_working_directory").is_none());
    }
}
