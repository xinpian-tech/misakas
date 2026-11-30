//! Read-only account views for the local Studio adapter. Merge these routes
//! inside `local_only`, like the rest of the Studio gateway.
//!
//! Misakas runs for one person on their own machine and has no accounts,
//! sign-ins, sessions, passkeys or sign-in history. Studio's account panels ask
//! for those things anyway, so each read answers with the truth: an empty list.
//!
//! In particular, `/api/account/devices` does not invent a row for the local
//! browser. A `DeviceView` describes an authenticated session: how it signed in
//! (`password` or `passkey`), when it signed in, its address and whether it
//! receives push. None of that exists here. The local identity in
//! `/api/auth/session` is a label for the single UI, not a session to list.
//!
//! Writes stay absent on purpose. There is no password to change, no passkey
//! challenge to answer, no device to rename or sign out, and no desktop action
//! to take, so those routes are not registered. `/api/preferences` lives in
//! `studio_gateway`, where its local files make a read and write truthful.

use crate::sessions::Sessions;
use axum::{Json, Router, routing::get};
use serde_json::Value;

/// Studio's account reads, each empty because local mode has no account.
pub fn routes() -> Router<Sessions> {
    Router::new()
        .route("/api/account/devices", get(devices))
        .route("/api/account/log", get(sign_in_log))
        .route("/api/account/passkeys", get(passkeys))
}

/// The devices signed in: none, because nothing signs in.
async fn devices() -> Json<Vec<Value>> {
    Json(Vec::new())
}

/// The sign-in attempts: none, because nothing signs in.
async fn sign_in_log() -> Json<Vec<Value>> {
    Json(Vec::new())
}

/// The account's passkeys: none, and none can be added while the local session
/// reports `passkeys_available: false`.
async fn passkeys() -> Json<Vec<Value>> {
    Json(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::to_bytes,
        http::{StatusCode, header},
        response::IntoResponse,
    };
    use serde_json::json;

    #[test]
    fn routes_are_bound_to_the_session_router() {
        let _: Router<Sessions> = routes();
    }

    #[tokio::test]
    async fn account_reads_are_empty_and_do_not_describe_a_session() {
        for response in [
            devices().await.into_response(),
            sign_in_log().await.into_response(),
            passkeys().await.into_response(),
        ] {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            // An empty JSON array, not a fabricated device, sign-in or passkey.
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!([]));
        }
    }
}
