//! Local Studio bootstrap. Merge these routes *before* the main router applies
//! `local_only` and its request body limit. The session view selects Studio's
//! single-device UI; it is not evidence of authentication or verification.
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const FILE: &str = "studio-preferences.json";

pub fn routes(dir: PathBuf) -> Router<crate::sessions::Sessions> {
    Router::new()
        .route("/api/auth/session", get(session))
        .route("/api/preferences", get(preferences).put(save_preferences))
        .with_state(dir)
}

async fn session() -> Json<Value> {
    Json(json!({
        "username": "local", "device_id": "local", "device_name": "Local Misakas",
        "desktop": false, "verified_at": null, "fresh_seconds": 0,
        "has_passkeys": false, "passkeys_available": false
    }))
}

type Problem = (StatusCode, Json<Value>);
fn problem(status: StatusCode, kind: &str, detail: &str) -> Problem {
    (
        status,
        Json(json!({"type": format!("urn:meka-studio:{kind}"),
        "title": status.canonical_reason(), "status": status.as_u16(), "detail": detail})),
    )
}
fn storage_error() -> Problem {
    problem(
        StatusCode::INTERNAL_SERVER_ERROR,
        "preferences-storage",
        "Could not access stored Studio preferences.",
    )
}

// Preserve arbitrary nested UI settings, but only the schema's `value` field.
fn envelope(body: Value) -> Option<Value> {
    let Value::Object(mut fields) = body else {
        return None;
    };
    let Value::Object(value) = fields.remove("value")? else {
        return None;
    };
    Some(json!({"value": value}))
}

async fn preferences(State(dir): State<PathBuf>) -> Result<Json<Value>, Problem> {
    match tokio::fs::read(dir.join(FILE)).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .ok()
            .and_then(envelope)
            .map(Json)
            .ok_or_else(storage_error),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Json(json!({"value": {}}))),
        Err(_) => Err(storage_error()),
    }
}

async fn save_preferences(
    State(dir): State<PathBuf>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<StatusCode, Problem> {
    let invalid = || {
        problem(
            StatusCode::BAD_REQUEST,
            "invalid-preferences",
            "Expected a JSON object with an object-valued 'value' field.",
        )
    };
    let Json(body) = body.map_err(|e| match e.status() {
        StatusCode::PAYLOAD_TOO_LARGE => problem(
            e.status(),
            "preferences-too-large",
            "Preferences exceed the request body limit.",
        ),
        _ => invalid(),
    })?;
    let prefs = envelope(body).ok_or_else(invalid)?;
    tokio::task::spawn_blocking(move || replace(&dir, &prefs))
        .await
        .map_err(|_| storage_error())?
        .map_err(|_| storage_error())?;
    Ok(StatusCode::NO_CONTENT)
}

// Same-directory rename: concurrent readers see a complete old or new value.
fn replace(dir: &Path, prefs: &Value) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    fs::create_dir_all(dir)?;
    let (temp, mut file) = loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".{FILE}.{}.{id}.tmp", std::process::id()));
        match fs::File::create_new(&path) {
            Ok(file) => break (path, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        serde_json::to_writer(&mut file, prefs)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, dir.join(FILE))
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_view_does_not_claim_verification() {
        let Json(view) = session().await;
        assert_eq!(view["desktop"], false);
        assert_eq!(view["verified_at"], Value::Null);
        assert_eq!(view["fresh_seconds"], 0);
        assert_eq!(view["has_passkeys"], false);
        assert_eq!(view["passkeys_available"], false);
    }

    #[tokio::test]
    async fn preferences_replace_persist_and_reject_invalid_writes() {
        let dir = std::env::temp_dir().join(format!(
            "misakas-studio-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let state = || State(dir.clone());
        assert_eq!(preferences(state()).await.unwrap().0, json!({"value": {}}));
        let save = |value| save_preferences(state(), Ok(Json(value)));
        for value in [
            json!({"old": true}),
            json!({"theme": "dark", "nested": [false, null]}),
        ] {
            let expected = json!({"value": value});
            assert_eq!(
                save(expected.clone()).await.unwrap(),
                StatusCode::NO_CONTENT
            );
            for invalid in [
                json!({}),
                json!([value]),
                json!({"value": null}),
                json!({"value": []}),
            ] {
                assert_eq!(save(invalid).await.unwrap_err().0, StatusCode::BAD_REQUEST);
            }
            assert_eq!(preferences(state()).await.unwrap().0, expected);
        }
        fs::write(dir.join(FILE), b"not JSON").unwrap();
        assert_eq!(
            preferences(state()).await.unwrap_err().0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
