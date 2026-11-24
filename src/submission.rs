use crate::{
    Session,
    chat::{Chat, Prompt, SETUP_TIMEOUT, Status},
    sessions::{PendingSource, Revision, Sessions},
};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::sync::oneshot;

#[derive(Deserialize)]
pub struct Input {
    text: String,
    model: Option<String>,
    edit_turn: Option<String>,
    request_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
enum Receipt {
    Dispatched {
        destination: u64,
        previous: Option<String>,
    },
    Accepted(u64),
    Rejected(String),
}

type Failure = (StatusCode, String);
fn unavailable(error: impl std::fmt::Display) -> Failure {
    (StatusCode::SERVICE_UNAVAILABLE, error.to_string())
}

fn valid_key(key: &str) -> bool {
    (1..=64).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Finish interrupted local commits and remove branches that never reached dispatch.
pub fn recover_branches(sessions: &Sessions) {
    for (id, marker) in sessions.pending_branches() {
        if let Err(error) = recover_branch(sessions, id, &marker) {
            eprintln!("Could not recover pending session {id}: {error}");
        }
    }
}

fn recover_branch(sessions: &Sessions, id: u64, marker: &Path) -> anyhow::Result<()> {
    let bytes = std::fs::read(marker)?;
    let Some(owner): Option<PendingSource> = serde_json::from_slice(&bytes)? else {
        return Ok(());
    };
    anyhow::ensure!(
        valid_key(&owner.request),
        "Invalid pending request for session {id}"
    );
    let Some((dir, _)) = sessions.submission(owner.session) else {
        return Ok(());
    };
    let path = dir.join("requests").join(owner.request);
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes)? {
            Receipt::Accepted(destination) if destination == id => sessions.publish(id)?,
            Receipt::Rejected(_) => sessions.discard(id)?,
            _ => {}
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => sessions.discard(id)?,
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn accepted(id: u64) -> Response {
    (StatusCode::ACCEPTED, [("x-session-id", id.to_string())]).into_response()
}

fn unresolved(id: u64) -> Response {
    (
        StatusCode::CONFLICT,
        [
            ("x-session-id", id.to_string()),
            ("x-submission-status", "unknown".into()),
        ],
        "Acknowledgement unavailable. Check this conversation before sending again.",
    )
        .into_response()
}

fn save(path: Option<&Path>, receipt: &impl Serialize) -> Result<(), Failure> {
    if let Some(path) = path {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(receipt).map_err(unavailable)?)
            .map_err(unavailable)?;
        std::fs::rename(tmp, path).map_err(unavailable)?;
    }
    Ok(())
}

async fn connected(chat: &mut Chat) -> Result<(), Failure> {
    let view = tokio::time::timeout(
        SETUP_TIMEOUT + std::time::Duration::from_secs(1),
        chat.view.wait_for(|v| v.status != Status::Connecting),
    )
    .await
    .map_err(unavailable)?
    .map_err(unavailable)?;
    if view.status == Status::Offline {
        return Err(unavailable(
            view.error.as_deref().unwrap_or("Adapter offline"),
        ));
    }
    Ok(())
}

async fn replay(
    sessions: &Sessions,
    source: u64,
    path: &Path,
    text: &str,
) -> Result<Response, Failure> {
    let bytes = std::fs::read(path).map_err(unavailable)?;
    let receipt = serde_json::from_slice(&bytes).map_err(unavailable)?;
    match receipt {
        Receipt::Accepted(id) => {
            sessions.publish(id).map_err(unavailable)?;
            Ok(accepted(id))
        }
        Receipt::Rejected(detail) => Err((StatusCode::CONFLICT, detail)),
        Receipt::Dispatched {
            destination,
            previous,
        } => {
            let mut chat = sessions
                .recover(destination)
                .ok_or_else(|| unavailable("Session unavailable"))?;
            // A private branch can only have one submission after its fork point.
            // A shared thread may contain identical text from another request.
            let latest = path.with_file_name("latest.json");
            let last_request: Option<String> = std::fs::read(latest)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .flatten();
            let exclusive = destination != source
                || last_request
                    .as_deref()
                    .is_some_and(|key| path.file_name().is_some_and(|name| name == key));
            if connected(&mut chat).await.is_ok() && exclusive {
                let confirmed = {
                    let view = chat.view.borrow();
                    let mut users = view.messages.iter().filter(|m| m.role == "user");
                    let found_previous = previous.is_none_or(|id| users.any(|m| m.turn == id));
                    found_previous && users.next().is_some_and(|m| m.text.trim() == text)
                };
                if confirmed {
                    save(Some(path), &Receipt::Accepted(destination))?;
                    sessions.publish(destination).map_err(unavailable)?;
                    return Ok(accepted(destination));
                }
            }
            Ok(unresolved(destination))
        }
    }
}

async fn deliver(sessions: Sessions, source: u64, input: Input) -> Result<Response, Failure> {
    let text = input.text.trim();
    if text.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Enter a message".into()));
    }
    let (dir, gate) = sessions
        .submission(source)
        .ok_or((StatusCode::NOT_FOUND, "Unknown session".into()))?;
    let _guard = gate
        .try_lock()
        .map_err(|_| unavailable("Another submission is being processed. Check again shortly."))?;
    if input
        .request_id
        .as_deref()
        .is_some_and(|key| !valid_key(key))
    {
        return Err((StatusCode::BAD_REQUEST, "Invalid request ID".into()));
    }
    if let Some(journal) = &sessions.journal {
        let matches = journal
            .record(
                source,
                input.request_id.as_deref(),
                text,
                input.model.as_deref(),
                input.edit_turn.as_deref(),
            )
            .await
            .map_err(|error| {
                eprintln!("Recording prompt in PostgreSQL failed: {error}");
                unavailable("Prompt journal unavailable. Retry with the same request ID.")
            })?;
        if !matches {
            return Err((
                StatusCode::CONFLICT,
                "Request ID already used with different input".into(),
            ));
        }
    }
    let mut receipt: Option<PathBuf> = None;
    if let Some(key) = &input.request_id {
        let folder = dir.join("requests");
        std::fs::create_dir_all(&folder).map_err(unavailable)?;
        let path = folder.join(key);
        if path.try_exists().map_err(unavailable)? {
            return replay(&sessions, source, &path, text).await;
        }
        receipt = Some(path);
    }
    let receipt = receipt.as_deref();
    let mut id = source;
    let prepare = async {
        if let Some(turn) = &input.edit_turn {
            id = sessions
                .create(Some(Revision {
                    session: source,
                    turn,
                    request: input.request_id.as_deref(),
                }))
                .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?
                .id;
        }
        let mut chat = sessions
            .chat(id)
            .ok_or_else(|| unavailable("Session unavailable"))?;
        connected(&mut chat).await?;
        let previous = chat
            .view
            .borrow()
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.turn.clone());
        if source == id {
            let folder = dir.join("requests");
            if receipt.is_some() || folder.exists() {
                save(Some(&folder.join("latest.json")), &input.request_id)?;
            }
        }
        save(
            receipt,
            &Receipt::Dispatched {
                destination: id,
                previous,
            },
        )?;
        let (accepted, reply) = oneshot::channel();
        chat.prompts
            .try_send(Prompt {
                text: text.into(),
                model: input.model,
                accepted,
            })
            .map_err(|_| unavailable("Adapter unavailable or busy"))?;
        Ok((chat, reply))
    }
    .await;
    let outcome = match prepare {
        Ok((_lease, reply)) => {
            match tokio::time::timeout(SETUP_TIMEOUT + std::time::Duration::from_secs(2), reply)
                .await
            {
                Ok(Ok(Ok(()))) => {
                    save(receipt, &Receipt::Accepted(id))?;
                    sessions.publish(id).map_err(unavailable)?;
                    return Ok(accepted(id));
                }
                Ok(Ok(Err(detail))) => (StatusCode::CONFLICT, detail),
                _ => return Ok(unresolved(id)),
            }
        }
        Err(error) => error,
    };
    save(receipt, &Receipt::Rejected(outcome.1.clone()))?;
    if id != source {
        sessions.discard(id).map_err(unavailable)?;
    }
    Err(outcome)
}

pub async fn submit(
    State(sessions): State<Sessions>,
    Query(query): Query<Session>,
    Json(input): Json<Input>,
) -> Response {
    // Finish recording the outcome even when the browser disconnects.
    match tokio::spawn(deliver(sessions, query.session.unwrap_or(1), input)).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => error.into_response(),
        Err(error) => unavailable(error).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatAdapter, Conversation, Message};
    use tokio::sync::{mpsc, watch};

    struct FakeAdapter;
    impl ChatAdapter for FakeAdapter {
        fn name(&self) -> &'static str {
            "test"
        }
        async fn run(
            self,
            mut prompts: mpsc::Receiver<Prompt>,
            view: watch::Sender<Conversation>,
        ) -> anyhow::Result<()> {
            view.send_modify(|s| s.status = Status::Ready);
            while let Some(prompt) = prompts.recv().await {
                if prompt.text == "reject" {
                    let _ = prompt.accepted.send(Err("rejected".into()));
                    continue;
                }
                view.send_modify(|s| {
                    let order = s.messages.len();
                    s.messages.push(Message {
                        order,
                        id: None,
                        role: "user",
                        turn: order.to_string(),
                        text: prompt.text.clone(),
                        image: None,
                    });
                });
                if prompt.text != "lost acknowledgement" {
                    let _ = prompt.accepted.send(Ok(()));
                }
            }
            Ok(())
        }
    }

    fn request(key: &str, text: &str, revision: bool) -> Input {
        Input {
            request_id: Some(key.into()),
            text: text.into(),
            model: None,
            edit_turn: revision.then(|| "0".into()),
        }
    }

    #[tokio::test]
    #[ignore = "requires a scratch database in MISAKAS_TEST_DATABASE_URL"]
    async fn postgres_journals_before_dispatch_and_deduplicates_retries() {
        use crate::postgres::PromptJournal;
        let url = std::env::var("MISAKAS_TEST_DATABASE_URL").unwrap();
        let (db, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        let instance = format!(
            "test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(&instance);
        let mut sessions =
            Sessions::open(root.clone(), |_| Chat::start(FakeAdapter), |_, _| Ok(())).unwrap();
        sessions.journal = Some(PromptJournal::open(&url, instance.clone()).await.unwrap());
        let lease = sessions.chat(1).unwrap();
        for _ in 0..2 {
            let response = deliver(sessions.clone(), 1, request("same", "hello", false))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
        }
        let conflict = deliver(sessions.clone(), 1, request("same", "different", false))
            .await
            .unwrap_err();
        assert_eq!(conflict.0, StatusCode::CONFLICT);
        // PostgreSQL rejects NUL in a text parameter. A failed write must never reach the adapter.
        let failed = deliver(sessions.clone(), 1, request("invalid", "bad\0text", false))
            .await
            .unwrap_err();
        assert_eq!(failed.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(lease.view.borrow().messages.len(), 1);

        let mut revision = request("edit", "replacement", true);
        revision.model = Some("chosen-model".into());
        deliver(sessions.clone(), 1, revision).await.unwrap();
        let rows = db
            .query(
                "SELECT prompt, model, edit_turn FROM misakas_prompt_submissions
            WHERE instance_id=$1 AND source_session=1 ORDER BY id",
                &[&instance],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get::<_, String>(0), "hello");
        assert_eq!(rows[1].get::<_, String>(1), "chosen-model");
        assert_eq!(rows[1].get::<_, String>(2), "0");
        db.execute(
            "DELETE FROM misakas_prompt_submissions WHERE instance_id=$1",
            &[&instance],
        )
        .await
        .unwrap();
        drop(sessions);
        drop(lease);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn revisions_rejections_recovery_and_idle_leases() {
        let root = std::env::temp_dir().join(format!(
            "misakas-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("summary.json"), b"{").unwrap();
        let open =
            || Sessions::open(root.clone(), |_| Chat::start(FakeAdapter), |_, _| Ok(())).unwrap();
        let sessions = open();
        assert_eq!(sessions.list()[0].title, "New chat");
        let lease = sessions.chat(1).unwrap();
        let sent = deliver(sessions.clone(), 1, request("first", "hello", false))
            .await
            .unwrap();
        assert_eq!(sent.status(), StatusCode::ACCEPTED);
        deliver(sessions.clone(), 1, request("first", "hello", false))
            .await
            .unwrap();
        assert_eq!(lease.view.borrow().messages.len(), 1);
        assert!(
            deliver(sessions.clone(), 1, request("bad", "reject", true))
                .await
                .is_err()
        );
        assert_eq!(sessions.list().len(), 1);
        sessions
            .create(Some(Revision {
                session: 1,
                turn: "0",
                request: Some("interrupted"),
            }))
            .unwrap();
        recover_branches(&sessions);
        assert!(sessions.pending_branches().is_empty());
        let ordinary = request("ordinary", "lost acknowledgement", false);
        assert_eq!(
            deliver(sessions.clone(), 1, ordinary)
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            deliver(
                sessions.clone(),
                1,
                request("ordinary", "lost acknowledgement", false)
            )
            .await
            .unwrap()
            .status(),
            StatusCode::ACCEPTED
        );
        let pending = deliver(
            sessions.clone(),
            1,
            request("lost", "lost acknowledgement", true),
        )
        .await
        .unwrap();
        assert_eq!(pending.headers()["x-submission-status"], "unknown");
        assert_eq!(sessions.list().len(), 1);
        assert_eq!(open().list().len(), 1);
        let recovered = deliver(
            sessions.clone(),
            1,
            request("lost", "lost acknowledgement", true),
        )
        .await
        .unwrap();
        assert_eq!(recovered.status(), StatusCode::ACCEPTED);
        assert_eq!(
            pending.headers()["x-session-id"],
            recovered.headers()["x-session-id"]
        );
        assert_eq!(open().list().len(), 2);
        sessions.reap_idle(std::time::Duration::ZERO);
        assert!(
            lease
                .prompts
                .same_channel(&sessions.chat(1).unwrap().prompts)
        );
        let old = lease.prompts.downgrade();
        drop(lease);
        sessions.reap_idle(std::time::Duration::ZERO);
        assert!(old.upgrade().is_none());
        drop(sessions);
        std::fs::remove_dir_all(root).unwrap();
    }
}
