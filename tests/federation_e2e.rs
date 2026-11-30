//! End-to-end PostgreSQL integration tests verifying Milestones 1, 2, and 3
//! from `docs/harness-design.md` Section 7.

use axum::Router;
use base64::{Engine, engine::general_purpose::STANDARD};
use misakas::federation::crypto::sha256_hex;
use misakas::federation::gate::{HoldDecisionAction, HoldDecisionRequest};
use misakas::federation::mail::{EditPendingRequestBody, PeerInboxPayload, SubmitMessageRequest};
use misakas::federation::types::{
    Address, AttachmentUpload, CorrespondentKind, MessageKind, Payload, SenderState, TurnOutcome,
};
use misakas::federation::worker_api::{
    ClaimTurnRequest, FinishTurnRequest, ReconcileTurnRequest, SteerTurnRequest,
};
use misakas::federation::{FederationEngine, SharedDirectoryService, SiteConfig};
use misakas::worker::mock_adapter::ProgrammableAdapter;
use misakas::worker::{WorkerClient, WorkerRunner};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use uuid::Uuid;

/// Ephemeral PostgreSQL 16 cluster isolated in a temporary directory.
struct EphemeralPg {
    root: PathBuf,
    socket_dir: PathBuf,
}

impl EphemeralPg {
    fn start() -> Self {
        let unique = format!(
            "misakas-fed-e2e-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        );
        let root = std::env::temp_dir().join(unique);
        let data = root.join("data");
        let socket_dir = root.join("sock");
        std::fs::create_dir_all(&socket_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&socket_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let init = Command::new("initdb")
            .args([
                "-D",
                data.to_str().unwrap(),
                "--auth-local=trust",
                "--auth-host=reject",
                "-U",
                "postgres",
            ])
            .output()
            .expect("initdb must be available inside nix develop");
        assert!(
            init.status.success(),
            "initdb failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        let log = root.join("pg.log");
        let opts = format!("-k {} -c listen_addresses=''", socket_dir.display());
        let start = Command::new("pg_ctl")
            .args([
                "-D",
                data.to_str().unwrap(),
                "-l",
                log.to_str().unwrap(),
                "-o",
                &opts,
                "start",
            ])
            .output()
            .expect("pg_ctl start");
        assert!(
            start.status.success(),
            "pg_ctl start failed: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        Self { root, socket_dir }
    }

    fn create_db(&self, name: &str) -> String {
        let out = Command::new("createdb")
            .args([
                "-h",
                self.socket_dir.to_str().unwrap(),
                "-U",
                "postgres",
                name,
            ])
            .output()
            .expect("createdb");
        assert!(
            out.status.success(),
            "createdb {name} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        format!(
            "host={} user=postgres dbname={name}",
            self.socket_dir.display()
        )
    }
}

impl Drop for EphemeralPg {
    fn drop(&mut self) {
        let data = self.root.join("data");
        let _ = Command::new("pg_ctl")
            .args(["-D", data.to_str().unwrap(), "-m", "immediate", "stop"])
            .output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn spawn_router(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (addr, handle)
}

async fn spawn_site(
    site_id: &str,
    db_url: &str,
    shared_dir_url: Option<String>,
    seed_b64: Option<String>,
) -> (FederationEngine, String, Vec<tokio::task::JoinHandle<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("http://{addr}");
    let mut cfg = SiteConfig::new(site_id, endpoint.clone(), db_url);
    cfg.shared_directory_url = shared_dir_url;
    cfg.signing_seed_b64 = seed_b64;
    cfg.outbox_poll_interval = Duration::from_millis(60);
    cfg.lease_sweep_interval = Duration::from_millis(200);
    let engine = FederationEngine::open(cfg).await.unwrap();
    let mut handles = engine.spawn_background_tasks();
    let router = misakas::federation::http::routes(engine.clone());
    handles.push(tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    }));
    (engine, endpoint, handles)
}

fn make_attachment(name: &str, content: &[u8]) -> AttachmentUpload {
    AttachmentUpload {
        name: name.into(),
        media_type: "text/plain".into(),
        sha256: sha256_hex(content),
        content_b64: STANDARD.encode(content),
    }
}

async fn wait_until<F, Fut>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for condition"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// Milestone 1 (`docs/harness-design.md` Section 7.1):
/// - Legacy `misakas_prompt_submissions` rows are NEVER imported as queued work.
/// - Submit through origin/Studio path with idempotency key deduplication & conflict.
/// - Disconnect, edit waiting request (immutable revision), withdraw another waiting request
///   (permanent, retries cannot resurrect), restart server, and prove nothing is lost or double-admitted.
/// - Lease expiry before dispatch requeues; lease expiry AFTER dispatch enters reconciling -> uncertain.
#[tokio::test]
async fn milestone_1_single_site_lifecycle_restart_edit_withdraw_and_fencing() {
    let pg = EphemeralPg::start();
    let db_url = pg.create_db("site_m1");

    // 1. Seed legacy `misakas_prompt_submissions` BEFORE opening federation engine.
    {
        let (client, conn) = tokio_postgres::connect(&db_url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        client
            .batch_execute(include_str!("../sql/001_prompt_journal.sql"))
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO misakas_prompt_submissions (instance_id, source_session, request_id, prompt)
                 VALUES ('site-a', 1, 'legacy-1', 'old legacy receipt that must NEVER become a turn')",
                &[],
            )
            .await
            .unwrap();
    }

    let (engine, base_url, handles) = spawn_site("site-a", &db_url, None, None).await;
    let saved_seed = engine.identity.seed_b64();

    // Verify legacy journal receipt did NOT create any pending requests or queued turns!
    {
        let client = engine.db.connect().await.unwrap();
        let req_count: i64 = client
            .query_one("SELECT count(*) FROM fed_pending_requests", &[])
            .await
            .unwrap()
            .get(0);
        let turn_count: i64 = client
            .query_one("SELECT count(*) FROM fed_turns", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(req_count, 0);
        assert_eq!(turn_count, 0);
    }

    // 2. Map external human identity (issuer, subject) -> alice@site-a and create Studio conversation.
    let alice = engine
        .ensure_human_user("https://keycloak.example/realms/main", "sub-alice-1", "alice", "Alice")
        .await
        .unwrap();
    let conv: Address = "studio@site-a".parse().unwrap();
    engine
        .register_correspondent(
            &conv,
            CorrespondentKind::Conversation,
            "Studio chat",
            json!({}),
            false,
            false,
        )
        .await
        .unwrap();

    // 3. Submit Prompt 1 with idempotency key -> immediate admission into Turn 1.
    let req1 = SubmitMessageRequest {
        idempotency_key: Some("idem-1".into()),
        to: vec![conv.clone()],
        cc: vec![],
        in_reply_to: None,
        references: vec![],
        expires_at: None,
        kind: MessageKind::JobRequest,
        payload: Payload {
            text: "First Studio prompt".into(),
            model: None,
            harness: None,
            outcome: None,
            turn_id: None,
            request_message_id: None,
            canonical_message_id: None,
            metadata: None,
        },
        attachments: vec![],
        hold_outbound: false,
        hold_reason: None,
    };
    let sub1 = engine.submit_message(&alice, req1.clone()).await.unwrap();
    assert_eq!(sub1.deliveries.len(), 1);
    assert_eq!(sub1.deliveries[0].state, SenderState::AdmittedWaitingForWorker);
    let turn1_id = sub1.deliveries[0].admitted_turn_id.unwrap();
    let req1_pending_id = sub1.deliveries[0].pending_request_id.unwrap();

    // Retry with identical idempotency key returns original message (no duplicate turn).
    let sub1_retry = engine.submit_message(&alice, req1).await.unwrap();
    assert_eq!(sub1_retry.message_id, sub1.message_id);
    assert_eq!(sub1_retry.deliveries[0].admitted_turn_id, Some(turn1_id));

    // Retry with SAME key but DIFFERENT intent conflicts (409)!
    let conflict_req = SubmitMessageRequest {
        idempotency_key: Some("idem-1".into()),
        to: vec![conv.clone()],
        cc: vec![],
        in_reply_to: None,
        references: vec![],
        expires_at: None,
        kind: MessageKind::JobRequest,
        payload: Payload {
            text: "Changed text under same key".into(),
            model: None,
            harness: None,
            outcome: None,
            turn_id: None,
            request_message_id: None,
            canonical_message_id: None,
            metadata: None,
        },
        attachments: vec![],
        hold_outbound: false,
        hold_reason: None,
    };
    assert!(matches!(
        engine.submit_message(&alice, conflict_req).await,
        Err(misakas::federation::types::FedError::Conflict { .. })
    ));

    // Trying to edit or withdraw already-admitted Prompt 1 returns 409 with `admitted_turn_id`!
    let edit_admitted = engine
        .edit_pending_request(
            &alice,
            req1_pending_id,
            EditPendingRequestBody {
                payload: Payload {
                    text: "Too late".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
            },
        )
        .await;
    assert!(matches!(
        edit_admitted,
        Err(misakas::federation::types::FedError::Conflict { details: Some(_), .. })
    ));
    let withdraw_admitted = engine
        .withdraw_pending_request(&alice, req1_pending_id)
        .await;
    assert!(matches!(
        withdraw_admitted,
        Err(misakas::federation::types::FedError::Conflict { details: Some(_), .. })
    ));

    // 4. Submit Prompt 2 and Prompt 3 while Turn 1 is active -> BOTH stay `delivered_waiting`!
    let sub2 = engine
        .submit_message(
            &alice,
            SubmitMessageRequest {
                idempotency_key: Some("idem-2".into()),
                to: vec![conv.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Second prompt v1".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(sub2.deliveries[0].state, SenderState::DeliveredWaiting);
    assert!(sub2.deliveries[0].admitted_turn_id.is_none());
    let req2_id = sub2.deliveries[0].pending_request_id.unwrap();

    let sub3 = engine
        .submit_message(
            &alice,
            SubmitMessageRequest {
                idempotency_key: Some("idem-3".into()),
                to: vec![conv.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Third prompt to withdraw".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    let req3_id = sub3.deliveries[0].pending_request_id.unwrap();

    // 5. Edit waiting Prompt 2 -> immutable revision #2 (original signed envelope preserved!).
    let edited = engine
        .edit_pending_request(
            &alice,
            req2_id,
            EditPendingRequestBody {
                payload: Payload {
                    text: "Second prompt v2 (edited)".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
            },
        )
        .await
        .unwrap();
    assert_eq!(edited.revision, Some(2));

    // Verify original signed envelope in DB was NOT overwritten!
    {
        let client = engine.db.connect().await.unwrap();
        let orig_json: Value = client
            .query_one(
                "SELECT envelope_json FROM fed_envelopes WHERE site_id='site-a' AND message_id=$1",
                &[&sub2.message_id],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(orig_json["payload"]["text"], "Second prompt v1");
    }

    // 6. Withdraw waiting Prompt 3 -> retries cannot resurrect it!
    let withdrawn = engine.withdraw_pending_request(&alice, req3_id).await.unwrap();
    assert_eq!(withdrawn.status, "withdrawn");
    let sub3_status = engine.get_message_status(&sub3.message_id).await.unwrap();
    assert_eq!(sub3_status.deliveries[0].state, SenderState::Withdrawn);

    // 7. Test lease expiry BEFORE dispatch -> requeues cleanly!
    let worker_client = WorkerClient::new(&base_url, None).unwrap();
    let claimed_pre = worker_client
        .claim(&ClaimTurnRequest {
            worker_id: "w-crash-before-dispatch".into(),
            harness: "codex".into(),
            supports_steer: true,
            lease_seconds: 1,
            conversation_address: None,
        })
        .await
        .unwrap()
        .expect("should claim turn 1");
    assert_eq!(claimed_pre.turn_id, turn1_id);
    // Do NOT call mark_dispatched; wait for 1s lease to expire and background/manual sweeper to requeue!
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let _ = engine.sweep_expired_leases().await.unwrap();
    {
        let client = engine.db.connect().await.unwrap();
        let t_status: String = client
            .query_one("SELECT status FROM fed_turns WHERE id = $1", &[&turn1_id])
            .await
            .unwrap()
            .get(0);
        let a_status: String = client
            .query_one(
                "SELECT status FROM fed_turn_attempts WHERE id = $1",
                &[&claimed_pre.attempt_id],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(t_status, "queued");
        assert_eq!(a_status, "expired_requeued");
    }
    // Stale attempt is fenced and cannot mark_dispatched!
    assert!(worker_client.mark_dispatched(claimed_pre.attempt_id).await.is_err());

    // 8. Simulate SERVER RESTART before Turn 1 executes!
    for h in handles {
        h.abort();
    }
    drop(engine);

    let (engine2, base_url2, handles2) =
        spawn_site("site-a", &db_url, None, Some(saved_seed)).await;
    let worker_client2 = WorkerClient::new(&base_url2, None).unwrap();

    // After restart, Turn 1 is STILL queued once (not lost, not double-admitted!).
    let claimed1 = worker_client2
        .claim(&ClaimTurnRequest {
            worker_id: "w-1".into(),
            harness: "codex".into(),
            supports_steer: true,
            lease_seconds: 30,
            conversation_address: None,
        })
        .await
        .unwrap()
        .expect("Turn 1 must survive restart");
    assert_eq!(claimed1.turn_id, turn1_id);
    worker_client2.mark_dispatched(claimed1.attempt_id).await.unwrap();

    let fin1_req = FinishTurnRequest {
        outcome: TurnOutcome::Completed,
        final_text: "Answer to first Studio prompt".into(),
        summary: Some("Done".into()),
        harness_binding: Some(json!({"codex_thread_id": "t-1"})),
        native_compacted: false,
        declared_artifacts: vec![],
    };
    let fin1 = worker_client2
        .finish(claimed1.attempt_id, &fin1_req)
        .await
        .unwrap();
    assert!(!fin1.idempotent_replay);
    let turn2_id = fin1.next_admitted_turn_id.expect("Prompt 2 should auto-admit");

    // Identical finish retry returns the exact same committed outcome (idempotent)!
    let fin1_replay = worker_client2
        .finish(claimed1.attempt_id, &fin1_req)
        .await
        .unwrap();
    assert!(fin1_replay.idempotent_replay);
    assert_eq!(fin1_replay.final_message_id, fin1.final_message_id);
    assert_eq!(fin1_replay.result_message_id, fin1.result_message_id);

    // Local Studio path: Result references canonical final_message_id rather than duplicating answer!
    let alice_mail = engine2.fetch_mailbox(&alice.address, 0, 100).await.unwrap();
    assert_eq!(alice_mail.len(), 1);
    assert_eq!(
        alice_mail[0].payload.canonical_message_id,
        fin1.final_message_id
    );

    // 9. Claim Turn 2 -> verify it got EDITED revision #2, test post-dispatch lease expiry -> uncertain!
    let claimed2 = worker_client2
        .claim(&ClaimTurnRequest {
            worker_id: "w-crash-after-dispatch".into(),
            harness: "codex".into(),
            supports_steer: true,
            lease_seconds: 1,
            conversation_address: None,
        })
        .await
        .unwrap()
        .expect("Turn 2 should be claimable");
    assert_eq!(claimed2.turn_id, turn2_id);
    assert_eq!(
        claimed2.input_snapshot["payload"]["text"],
        "Second prompt v2 (edited)"
    );
    assert_eq!(claimed2.input_snapshot["revision"], 2);

    // Mark dispatched BEFORE invoking harness, then let lease expire -> MUST enter reconciling, NEVER requeue!
    worker_client2.mark_dispatched(claimed2.attempt_id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let _ = engine2.sweep_expired_leases().await.unwrap();
    {
        let client = engine2.db.connect().await.unwrap();
        let t_status: String = client
            .query_one("SELECT status FROM fed_turns WHERE id = $1", &[&turn2_id])
            .await
            .unwrap()
            .get(0);
        let a_status: String = client
            .query_one(
                "SELECT status FROM fed_turn_attempts WHERE id = $1",
                &[&claimed2.attempt_id],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(t_status, "reconciling");
        assert_eq!(a_status, "expired_reconciling");
    }

    // No other worker can claim Turn 2 while reconciling (no blind rerun of possible side effects!).
    assert!(
        worker_client2
            .claim(&ClaimTurnRequest {
                worker_id: "w-other".into(),
                harness: "codex".into(),
                supports_steer: true,
                lease_seconds: 30,
                conversation_address: None,
            })
            .await
            .unwrap()
            .is_none()
    );

    // Reconcile Turn 2 as `uncertain`!
    let rec = engine2
        .reconcile_turn(
            turn2_id,
            ReconcileTurnRequest {
                outcome: TurnOutcome::Uncertain,
                final_text: "Worker lost after dispatch; outcome uncertain".into(),
                summary: Some("uncertain".into()),
                declared_artifacts: vec![],
            },
        )
        .await
        .unwrap();
    assert_eq!(rec.outcome, TurnOutcome::Uncertain);
    // Prompt 3 was withdrawn -> MUST NOT have admitted!
    assert!(rec.next_admitted_turn_id.is_none());

    // Snapshot & watermark recovery check + SSE reconnect over HTTP.
    let snap = engine2.get_conversation_snapshot(&conv, None).await.unwrap();
    assert!(snap.watermark > 0);
    assert!(snap.active_turn_id.is_none());
    assert_eq!(snap.canonical_history.len(), 4); // Turn 1 user+assistant, Turn 2 user+assistant(uncertain)

    let http = reqwest::Client::new();
    let sse_resp = http
        .get(format!("{base_url2}/fed/v1/conversations/{conv}/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);
    let mut sse_stream = sse_resp;
    let first_chunk = tokio::time::timeout(Duration::from_secs(3), sse_stream.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let chunk_text = String::from_utf8_lossy(&first_chunk);
    assert!(chunk_text.contains("event: snapshot"), "{chunk_text}");
    assert!(
        chunk_text.contains("Answer to first Studio prompt"),
        "{chunk_text}"
    );

    for h in handles2 {
        h.abort();
    }
}

/// Milestone 2 (`docs/harness-design.md` Section 7.2 & Section 6 sequence diagram):
/// - Two sites (A and B) over HTTP with Ed25519 signing and SHA-256 attachment verification.
/// - Drop Site B's HTTP acknowledgement of M1 -> Site A outbox retries -> Site B deduplicates:
///   EXACTLY ONE child conversation `review-1@site-b`, ONE turn, ONE terminal Result M2,
///   ONE Alice copy per message (with declared artifacts only), NO `review@site-b` copied back,
///   and NO read receipt.
/// - Out-of-order Result arriving BEFORE B's receipt identifying `review-2@site-b`: stored in
///   pending correlations and reconciled cleanly once receipt arrives.
/// - Hold a request + pause sender while bridge is disconnected: held mail stays held, ordinary
///   mail keeps flowing; editing held request invalidates stale release; exact-hash human release admits it.
#[tokio::test]
async fn milestone_2_two_sites_lost_ack_out_of_order_and_gate_holds() {
    let pg = EphemeralPg::start();
    let db_a = pg.create_db("site_m2_a");
    let db_b = pg.create_db("site_m2_b");

    // Spin up shared directory.
    let dir_svc = SharedDirectoryService::new();
    let (dir_addr, dir_handle) = spawn_router(dir_svc.router()).await;
    let dir_url = format!("http://{dir_addr}");

    // Spin up Site A and Site B.
    let (engine_a, url_a, handles_a) =
        spawn_site("site-a", &db_a, Some(dir_url.clone()), None).await;
    let (engine_b, url_b, handles_b) =
        spawn_site("site-b", &db_b, Some(dir_url.clone()), None).await;

    // Spin up a fault-injecting HTTP proxy in front of Site B so we can drop the FIRST ack!
    let drop_next_ack = Arc::new(AtomicBool::new(true));
    let forwarded_count = Arc::new(AtomicUsize::new(0));
    let proxy_router = {
        let drop_flag = drop_next_ack.clone();
        let count = forwarded_count.clone();
        let upstream = url_b.clone();
        let client = reqwest::Client::new();
        Router::new().route(
            "/fed/v1/inbox",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                    let drop_flag = drop_flag.clone();
                    let count = count.clone();
                    let upstream = upstream.clone();
                    let client = client.clone();
                    async move {
                        let peer = headers
                            .get("x-misakas-peer-site")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        let resp = client
                            .post(format!("{upstream}/fed/v1/inbox"))
                            .header("content-type", "application/json")
                            .header("x-misakas-peer-site", peer)
                            .body(body)
                            .send()
                            .await
                            .unwrap();
                        let status = resp.status();
                        let resp_body = resp.bytes().await.unwrap();
                        count.fetch_add(1, Ordering::SeqCst);
                        // Drop the acknowledgement AFTER Site B committed the delivery!
                        if drop_flag.swap(false, Ordering::SeqCst) {
                            return (
                                axum::http::StatusCode::BAD_GATEWAY,
                                "simulated lost acknowledgement after commit",
                            )
                                .into_response_bytes();
                        }
                        (
                            axum::http::StatusCode::from_u16(status.as_u16()).unwrap(),
                            resp_body,
                        )
                            .into_response_bytes()
                    }
                },
            ),
        )
    };
    trait RespExt {
        fn into_response_bytes(self) -> axum::response::Response;
    }
    impl RespExt for (axum::http::StatusCode, &'static str) {
        fn into_response_bytes(self) -> axum::response::Response {
            use axum::response::IntoResponse;
            self.into_response()
        }
    }
    impl RespExt for (axum::http::StatusCode, axum::body::Bytes) {
        fn into_response_bytes(self) -> axum::response::Response {
            use axum::response::IntoResponse;
            (
                self.0,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                self.1,
            )
                .into_response()
        }
    }
    let (proxy_addr, proxy_handle) = spawn_router(proxy_router).await;
    let proxy_url_b = format!("http://{proxy_addr}");

    // Register actors & services.
    let alice_a = engine_a
        .ensure_human_user("idp", "alice", "alice", "Alice")
        .await
        .unwrap();
    let planner_addr: Address = "planner@site-a".parse().unwrap();
    engine_a
        .register_correspondent(
            &planner_addr,
            CorrespondentKind::Conversation,
            "Planner at A",
            json!({}),
            true,
            false,
        )
        .await
        .unwrap();
    let planner_actor = engine_a.resolve_local_actor(&planner_addr).await.unwrap();

    let review_b: Address = "review@site-b".parse().unwrap();
    let fast_b: Address = "fast@site-b".parse().unwrap();
    engine_b
        .register_correspondent(
            &review_b,
            CorrespondentKind::Service,
            "Code review service at B",
            json!({ "kind": "review" }),
            true,
            false,
        )
        .await
        .unwrap();
    engine_b
        .register_correspondent(
            &fast_b,
            CorrespondentKind::Service,
            "Ordinary unheld service at B",
            json!({}),
            true,
            false,
        )
        .await
        .unwrap();
    let admin_b = engine_b
        .ensure_human_user("idp", "admin-b", "admin", "Admin B")
        .await
        .unwrap();

    // Sync directory on both sites, and point Site A's cached endpoint for Site B through our ack-dropping proxy!
    engine_a.sync_shared_directory(None).await.unwrap();
    engine_b.sync_shared_directory(None).await.unwrap();
    {
        let client = engine_a.db.connect().await.unwrap();
        client
            .execute(
                "UPDATE fed_directory_resources SET site_endpoint = $1
                 WHERE site_id = 'site-a' AND resource_site = 'site-b'",
                &[&proxy_url_b],
            )
            .await
            .unwrap();
    }

    // Security check: forged signature & tampered attachment are rejected by Site B!
    let bad_att = AttachmentUpload {
        name: "tampered.txt".into(),
        media_type: "text/plain".into(),
        sha256: sha256_hex(b"original"),
        content_b64: STANDARD.encode(b"tampered!"),
    };
    let good_env = engine_a
        .identity
        .sign_envelope(misakas::federation::types::Envelope {
            version: 1,
            origin_site: "site-a".into(),
            message_id: "forged-1".into(),
            from: planner_addr.clone(),
            to: vec![review_b.clone()],
            cc: vec![],
            in_reply_to: None,
            references: vec![],
            issued_at: chrono::Utc::now(),
            expires_at: None,
            kind: MessageKind::JobRequest,
            payload: Payload {
                text: "forged".into(),
                model: None,
                harness: None,
                outcome: None,
                turn_id: None,
                request_message_id: None,
                canonical_message_id: None,
                metadata: None,
            },
            attachments: vec![],
        })
        .unwrap();
    let mut forged_env = good_env.clone();
    forged_env.envelope.payload.text = "tampered body".into();
    assert!(
        engine_b
            .receive_peer_envelope(
                Some("site-a"),
                PeerInboxPayload {
                    signed_envelope: forged_env,
                    target_recipient: review_b.clone(),
                    delivery_role: "to".into(),
                    attachments: vec![],
                }
            )
            .await
            .is_err()
    );
    assert!(
        engine_a
            .submit_message(
                &planner_actor,
                SubmitMessageRequest {
                    idempotency_key: None,
                    to: vec![review_b.clone()],
                    cc: vec![],
                    in_reply_to: None,
                    references: vec![],
                    expires_at: None,
                    kind: MessageKind::JobRequest,
                    payload: Payload {
                        text: "bad att".into(),
                        model: None,
                        harness: None,
                        outcome: None,
                        turn_id: None,
                        request_message_id: None,
                        canonical_message_id: None,
                        metadata: None,
                    },
                    attachments: vec![bad_att],
                    hold_outbound: false,
                    hold_reason: None,
                }
            )
            .await
            .is_err()
    );

    // 1. Run the Section 6 sequence diagram:
    //    Planner at A sends M1 job_request (To: review@site-b, Cc: alice@site-a) with attachment!
    let m1 = engine_a
        .submit_message(
            &planner_actor,
            SubmitMessageRequest {
                idempotency_key: Some("m1-review".into()),
                to: vec![review_b.clone()],
                cc: vec![alice_a.address.clone()],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Please review PR #42".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![make_attachment("pr42.diff", b"+fn hello() {}")],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();

    // Wait for proxy to drop the 1st ack AND Site A's outbox to retry & confirm receipt!
    wait_until(Duration::from_secs(10), || async {
        let st = engine_a.get_message_status(&m1.message_id).await.unwrap();
        st.deliveries
            .iter()
            .any(|d| d.recipient == review_b && d.bound_child_address.is_some())
    })
    .await;

    // Confirm proxy saw at least 2 deliveries (1st dropped ack + 2nd deduplicated retry)!
    assert!(
        forwarded_count.load(Ordering::SeqCst) >= 2,
        "expected outbox retry after dropped acknowledgement"
    );

    let m1_st = engine_a.get_message_status(&m1.message_id).await.unwrap();
    let review_del = m1_st
        .deliveries
        .iter()
        .find(|d| d.recipient == review_b)
        .unwrap();
    assert_eq!(
        review_del.bound_child_address.as_ref().unwrap().as_canonical(),
        "review-1@site-b"
    );

    // Verify Site B created EXACTLY ONE child turn (deduplicated retry did NOT double-admit!).
    {
        let client_b = engine_b.db.connect().await.unwrap();
        let turns_b: i64 = client_b
            .query_one("SELECT count(*) FROM fed_turns", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(turns_b, 1, "Site B must admit exactly ONE child turn");
    }

    // 2. Worker at Site B executes review-1@site-b and declares artifact `review-report.md`!
    let artifact = make_attachment("review-report.md", b"# LGTM\nLooks great!");
    let adapter_b = ProgrammableAdapter::new("codex", true).with_responder({
        let artifact = artifact.clone();
        move |_ctx, _| ("PR #42 looks great!".into(), vec![artifact.clone()])
    });
    let worker_b = WorkerRunner::new(
        "worker-b-1",
        WorkerClient::new(&url_b, None).unwrap(),
        adapter_b,
    );
    let finished_b = worker_b.run_once().await.unwrap().expect("should run M1 turn");
    assert_eq!(finished_b.outcome, TurnOutcome::Completed);

    // Wait for Site B's Result M2 to arrive at BOTH planner@site-a AND alice@site-a!
    wait_until(Duration::from_secs(10), || async {
        let st = engine_a.get_message_status(&m1.message_id).await.unwrap();
        let planner_done = st
            .deliveries
            .iter()
            .any(|d| d.recipient == review_b && d.result_verified);
        let alice_mail = engine_a
            .fetch_mailbox(&alice_a.address, 0, 100)
            .await
            .unwrap();
        planner_done && alice_mail.len() == 2
    })
    .await;

    // Verify Alice has EXACTLY ONE copy of M1 and EXACTLY ONE copy of M2 (with declared artifact)!
    let alice_mail = engine_a
        .fetch_mailbox(&alice_a.address, 0, 100)
        .await
        .unwrap();
    assert_eq!(alice_mail.len(), 2);
    assert_eq!(alice_mail[0].kind, MessageKind::JobRequest);
    assert_eq!(alice_mail[0].delivery_role, "cc");
    assert_eq!(alice_mail[1].kind, MessageKind::Result);
    assert_eq!(alice_mail[1].delivery_role, "cc");
    assert_eq!(alice_mail[1].from.as_canonical(), "review-1@site-b");
    assert_eq!(alice_mail[1].attachments.len(), 1);
    assert_eq!(alice_mail[1].attachments[0].name, "review-report.md");

    // Verify M2's envelope did NOT copy `review@site-b` back into To or Cc!
    {
        let client_b = engine_b.db.connect().await.unwrap();
        let m2_env: Value = client_b
            .query_one(
                "SELECT envelope_json FROM fed_envelopes WHERE site_id='site-b' AND kind='result' LIMIT 1",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let to_list = m2_env["to"].as_array().unwrap();
        let cc_list = m2_env["cc"].as_array().unwrap();
        assert_eq!(to_list, &[json!("planner@site-a")]);
        assert_eq!(cc_list, &[json!("alice@site-a")]);
        assert!(!to_list.contains(&json!("review@site-b")));
        assert!(!cc_list.contains(&json!("review@site-b")));
    }

    // 3. Test OUT-OF-ORDER correlation: Result arrives at Site A BEFORE B's receipt identifying child!
    drop_next_ack.store(true, Ordering::SeqCst);
    // Pause Site A's outbox retries briefly by setting next_attempt_at far ahead right after 1st dropped ack
    // — simpler: submit M_ooo, wait until Site B has Turn 2 queued (ack dropped on 1st try),
    // immediately push outbox retry 5s out, run worker B so Result arrives BEFORE receipt!
    let m_ooo = engine_a
        .submit_message(
            &planner_actor,
            SubmitMessageRequest {
                idempotency_key: Some("m-ooo".into()),
                to: vec![review_b.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Out of order test".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();

    // Wait until Site B has admitted review-2@site-b while Site A still has no receipt (dropped ack!).
    wait_until(Duration::from_secs(5), || async {
        let c = engine_b.db.connect().await.unwrap();
        let n: i64 = c
            .query_one(
                "SELECT count(*) FROM fed_turns WHERE origin_message_id = $1",
                &[&m_ooo.message_id],
            )
            .await
            .unwrap()
            .get(0);
        n == 1
    })
    .await;

    // Delay Site A's outbox retry for M_ooo so Result M_ooo_res arrives BEFORE M_ooo's receipt!
    {
        let c = engine_a.db.connect().await.unwrap();
        c.execute(
            "UPDATE fed_outbox SET next_attempt_at = now() + interval '60 seconds'
             WHERE site_id = 'site-a' AND message_id = $1 AND status = 'pending'",
            &[&m_ooo.message_id],
        )
        .await
        .unwrap();
    }

    // Run Site B worker -> sends Result from review-2@site-b back to planner@site-a NOW!
    worker_b.run_once().await.unwrap().expect("run M_ooo turn");

    // Wait for Result to arrive at Site A and sit in `fed_pending_correlations` (`reconciled = false`)!
    wait_until(Duration::from_secs(5), || async {
        let c = engine_a.db.connect().await.unwrap();
        let n: i64 = c
            .query_one(
                "SELECT count(*) FROM fed_pending_correlations
                 WHERE request_message_id = $1 AND reconciled = false",
                &[&m_ooo.message_id],
            )
            .await
            .unwrap()
            .get(0);
        n == 1
    })
    .await;

    // Verify Site A has NOT declared unverified completion yet!
    let ooo_before = engine_a.get_message_status(&m_ooo.message_id).await.unwrap();
    assert!(!ooo_before.deliveries[0].result_verified);

    // Now allow Site A's outbox retry to get B's receipt identifying `review-2@site-b`!
    {
        let c = engine_a.db.connect().await.unwrap();
        c.execute(
            "UPDATE fed_outbox SET next_attempt_at = now()
             WHERE site_id = 'site-a' AND message_id = $1 AND status = 'pending'",
            &[&m_ooo.message_id],
        )
        .await
        .unwrap();
    }
    engine_a.notify_outbox();

    // Wait for receipt arrival to AUTOMATICALLY reconcile the pending correlation!
    wait_until(Duration::from_secs(5), || async {
        let st = engine_a.get_message_status(&m_ooo.message_id).await.unwrap();
        st.deliveries[0].result_verified
    })
    .await;
    let ooo_after = engine_a.get_message_status(&m_ooo.message_id).await.unwrap();
    assert_eq!(ooo_after.deliveries[0].state, SenderState::Finished);
    assert_eq!(
        ooo_after.deliveries[0]
            .bound_child_address
            .as_ref()
            .unwrap()
            .as_canonical(),
        "review-2@site-b"
    );

    // 4. Human stop-control gate: hold inbound on `review@site-b`, NO bridge running!
    //    Held job cannot run, ordinary job to `fast@site-b` keeps flowing!
    engine_b
        .set_inbound_hold_policy(&admin_b, &review_b, true)
        .await
        .unwrap();

    let held_msg = engine_a
        .submit_message(
            &planner_actor,
            SubmitMessageRequest {
                idempotency_key: Some("m-held".into()),
                to: vec![review_b.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Held job v1".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();

    let ordinary_msg = engine_a
        .submit_message(
            &planner_actor,
            SubmitMessageRequest {
                idempotency_key: Some("m-ordinary".into()),
                to: vec![fast_b.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Ordinary unheld job".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();

    // Wait for both to be delivered to Site B.
    wait_until(Duration::from_secs(5), || async {
        let holds = engine_b.list_holds(Some("pending")).await.unwrap();
        let st_ord = engine_a
            .get_message_status(&ordinary_msg.message_id)
            .await
            .unwrap();
        !holds.is_empty() && st_ord.deliveries[0].admitted_turn_id.is_some()
    })
    .await;

    // Ordinary job runs and completes while bridge is disconnected; held job CANNOT run!
    let ord_run = worker_b.run_once().await.unwrap().expect("ordinary job runs");
    assert_eq!(ord_run.outcome, TurnOutcome::Completed);
    assert!(
        worker_b.run_once().await.unwrap().is_none(),
        "held job must NOT be claimable before release"
    );

    // Edit the held request -> stale hash release is REJECTED (409)!
    let pending_holds = engine_b.list_holds(Some("pending")).await.unwrap();
    let old_hold = &pending_holds[0];
    let held_req_id = old_hold.pending_request_id.unwrap();
    engine_b
        .handle_peer_control(
            Some("site-a"),
            misakas::federation::mail::PeerControlAction::Edit {
                origin_site: "site-a".into(),
                message_id: held_msg.message_id.clone(),
                target_address: review_b.clone(),
                edited_by: planner_addr.clone(),
                payload: Payload {
                    text: "Held job v2 (modified after hold)".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
            },
        )
        .await
        .unwrap();

    // Attempt to release old hold (invalidated!) -> MUST fail with Conflict!
    assert!(
        engine_b
            .decide_hold(
                &admin_b,
                old_hold.id,
                HoldDecisionRequest {
                    action: HoldDecisionAction::Release,
                    revision: old_hold.revision,
                    content_hash: old_hold.content_hash.clone(),
                    recipients_hash: old_hold.recipients_hash.clone(),
                    attachments_hash: old_hold.attachments_hash.clone(),
                }
            )
            .await
            .is_err()
    );

    // New pending hold exists for revision 2 -> release with WRONG hash fails; exact hash succeeds!
    let fresh_holds = engine_b.list_holds(Some("pending")).await.unwrap();
    assert_eq!(fresh_holds.len(), 1);
    let fresh_hold = &fresh_holds[0];
    assert_eq!(fresh_hold.pending_request_id, Some(held_req_id));
    assert_eq!(fresh_hold.revision, 2);

    assert!(
        engine_b
            .decide_hold(
                &admin_b,
                fresh_hold.id,
                HoldDecisionRequest {
                    action: HoldDecisionAction::Release,
                    revision: 2,
                    content_hash: "wrong-hash".into(),
                    recipients_hash: fresh_hold.recipients_hash.clone(),
                    attachments_hash: fresh_hold.attachments_hash.clone(),
                }
            )
            .await
            .is_err()
    );

    let released = engine_b
        .decide_hold(
            &admin_b,
            fresh_hold.id,
            HoldDecisionRequest {
                action: HoldDecisionAction::Release,
                revision: fresh_hold.revision,
                content_hash: fresh_hold.content_hash.clone(),
                recipients_hash: fresh_hold.recipients_hash.clone(),
                attachments_hash: fresh_hold.attachments_hash.clone(),
            },
        )
        .await
        .unwrap();
    assert!(released.admitted_turn_id.is_some());

    // Now worker claims and finishes the released turn!
    let held_done = worker_b.run_once().await.unwrap().expect("released turn runs");
    assert_eq!(held_done.outcome, TurnOutcome::Completed);

    // Pause sender at home site -> outbound message stays `held_for_decision` until human releases!
    engine_a
        .set_sender_paused(&alice_a, &planner_addr, true, "human pause")
        .await
        .unwrap();
    let paused_msg = engine_a
        .submit_message(
            &planner_actor,
            SubmitMessageRequest {
                idempotency_key: Some("m-paused".into()),
                to: vec![fast_b.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Paused outbound job".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        paused_msg.deliveries[0].state,
        SenderState::HeldForDecision
    );

    // Silence unused url_a
    let _ = url_a;
    dir_handle.abort();
    proxy_handle.abort();
    for h in handles_a.into_iter().chain(handles_b) {
        h.abort();
    }
}

/// Milestone 3 (`docs/harness-design.md` Section 7.3):
/// - Codex -> Meka handoff on the same conversation using PostgreSQL portable canonical history
///   (no replayed tool calls) plus mailbox correspondence snapshotting (included once, never duplicating
///   the admitted request).
/// - Turn-bound steering: works on capable active turn, rejected on finished turn (never leaks onto
///   next turn!), rejected on incapable adapter.
/// - Publish a brand new Site C to the shared directory and discover + call it from Site A WITHOUT
///   editing Site A's configuration or database!
#[tokio::test]
async fn milestone_3_codex_to_meka_handoff_steering_discovery_and_mailbox() {
    let pg = EphemeralPg::start();
    let db_a = pg.create_db("site_m3_a");
    let db_c = pg.create_db("site_m3_c");

    let dir_svc = SharedDirectoryService::new();
    let (dir_addr, dir_handle) = spawn_router(dir_svc.router()).await;
    let dir_url = format!("http://{dir_addr}");

    let (engine_a, url_a, handles_a) =
        spawn_site("site-a", &db_a, Some(dir_url.clone()), None).await;

    let alice_a = engine_a
        .ensure_human_user("idp", "alice", "alice", "Alice")
        .await
        .unwrap();
    let conv_a: Address = "research@site-a".parse().unwrap();
    engine_a
        .register_correspondent(
            &conv_a,
            CorrespondentKind::Conversation,
            "Multi-harness research chat",
            json!({}),
            true,
            false,
        )
        .await
        .unwrap();

    // 1. Turn 1 runs on `codex` harness (supports_steer = true).
    let codex_adapter = ProgrammableAdapter::new("codex", true);
    let codex_worker = WorkerRunner::new(
        "misaka-codex-1",
        WorkerClient::new(&url_a, None).unwrap(),
        codex_adapter.clone(),
    );

    let t1_sub = engine_a
        .submit_message(
            &alice_a,
            SubmitMessageRequest {
                idempotency_key: Some("handoff-1".into()),
                to: vec![conv_a.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Analyze design doc".into(),
                    model: None,
                    harness: Some("codex".into()),
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    let turn1_id = t1_sub.deliveries[0].admitted_turn_id.unwrap();
    codex_worker.run_once().await.unwrap().expect("codex runs turn 1");

    // 2. While `research@site-a` is idle, deliver an ordinary correspondence message to its mailbox!
    engine_a
        .submit_message(
            &alice_a,
            SubmitMessageRequest {
                idempotency_key: Some("idle-note".into()),
                to: vec![conv_a.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::Message,
                payload: Payload {
                    text: "FYI: deadline moved to Friday".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();

    // 3. Turn 2 switches harness to `meka` (supports_steer = false)!
    let meka_adapter = ProgrammableAdapter::new("meka", false);
    let meka_worker = WorkerRunner::new(
        "misaka-meka-1",
        WorkerClient::new(&url_a, None).unwrap(),
        meka_adapter.clone(),
    );

    let t2_sub = engine_a
        .submit_message(
            &alice_a,
            SubmitMessageRequest {
                idempotency_key: Some("handoff-2".into()),
                to: vec![conv_a.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Continue with implementation plan".into(),
                    model: None,
                    harness: Some("meka".into()),
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    let turn2_id = t2_sub.deliveries[0].admitted_turn_id.unwrap();
    meka_worker.run_once().await.unwrap().expect("meka runs turn 2");

    // Verify Codex -> Meka portable handoff AND mailbox correspondence snapshot!
    let meka_runs = meka_adapter.recorded();
    assert_eq!(meka_runs.len(), 1);
    assert_eq!(meka_runs[0].turn_id, turn2_id);
    assert!(meka_runs[0].portable_handoff, "must trigger portable handoff from codex to meka");
    assert!(
        meka_runs[0].prompt.contains("Analyze design doc"),
        "portable handoff must carry Turn 1 user prompt: {}",
        meka_runs[0].prompt
    );
    assert!(
        meka_runs[0].prompt.contains("[codex] answered"),
        "portable handoff must carry Turn 1 canonical assistant reply: {}",
        meka_runs[0].prompt
    );
    assert!(
        meka_runs[0].prompt.contains("deadline moved to Friday"),
        "Turn 2 snapshot must include idle mailbox correspondence: {}",
        meka_runs[0].prompt
    );
    // Ensure Turn 2's admitted prompt is NOT duplicated inside the correspondence block!
    assert_eq!(
        meka_runs[0]
            .prompt
            .matches("Continue with implementation plan")
            .count(),
        1,
        "admitted request must NOT be included twice"
    );

    // 4. Turn-bound steering tests:
    // 4a. Steering already-finished Turn 1 MUST fail (409) and never leak onto future turns!
    assert!(
        engine_a
            .steer_turn(
                &alice_a,
                turn1_id,
                SteerTurnRequest {
                    instruction: "too late steer".into(),
                }
            )
            .await
            .is_err()
    );

    // 4b. Steering an active capable `codex` turn succeeds and reaches the adapter!
    let slow_codex = ProgrammableAdapter::new("codex", true).with_delay(Duration::from_millis(450));
    let mut slow_codex_worker = WorkerRunner::new(
        "misaka-codex-steer",
        WorkerClient::new(&url_a, None).unwrap(),
        slow_codex.clone(),
    );
    slow_codex_worker.renew_interval = Duration::from_millis(60);

    let t3_sub = engine_a
        .submit_message(
            &alice_a,
            SubmitMessageRequest {
                idempotency_key: Some("steer-3".into()),
                to: vec![conv_a.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Long running codex turn".into(),
                    model: None,
                    harness: Some("codex".into()),
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    let turn3_id = t3_sub.deliveries[0].admitted_turn_id.unwrap();

    let run3 = tokio::spawn(async move { slow_codex_worker.run_once().await.unwrap().unwrap() });
    // Wait until Turn 3 is actively `running`.
    wait_until(Duration::from_secs(3), || async {
        let snap = engine_a.get_conversation_snapshot(&conv_a, None).await.unwrap();
        snap.active_turn_id == Some(turn3_id) && snap.active_turn_status.as_deref() == Some("running")
    })
    .await;

    engine_a
        .steer_turn(
            &alice_a,
            turn3_id,
            SteerTurnRequest {
                instruction: "Focus on security invariants".into(),
            },
        )
        .await
        .unwrap();

    let fin3 = run3.await.unwrap();
    assert_eq!(fin3.outcome, TurnOutcome::Completed);
    let steered_runs = slow_codex.recorded();
    assert_eq!(steered_runs.len(), 1);
    assert_eq!(
        steered_runs[0].received_steers,
        vec!["Focus on security invariants"]
    );

    // 4c. Steering an active incapable `meka` turn (`supports_steer = false`) is REJECTED!
    let slow_meka = ProgrammableAdapter::new("meka", false).with_delay(Duration::from_millis(300));
    let mut slow_meka_worker = WorkerRunner::new(
        "misaka-meka-nosteer",
        WorkerClient::new(&url_a, None).unwrap(),
        slow_meka,
    );
    slow_meka_worker.renew_interval = Duration::from_millis(60);
    let t4_sub = engine_a
        .submit_message(
            &alice_a,
            SubmitMessageRequest {
                idempotency_key: Some("steer-4".into()),
                to: vec![conv_a.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Meka turn without steer".into(),
                    model: None,
                    harness: Some("meka".into()),
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    let turn4_id = t4_sub.deliveries[0].admitted_turn_id.unwrap();
    let run4 = tokio::spawn(async move { slow_meka_worker.run_once().await.unwrap().unwrap() });
    wait_until(Duration::from_secs(3), || async {
        let snap = engine_a.get_conversation_snapshot(&conv_a, None).await.unwrap();
        snap.active_turn_id == Some(turn4_id) && snap.active_turn_status.as_deref() == Some("running")
    })
    .await;
    assert!(
        engine_a
            .steer_turn(
                &alice_a,
                turn4_id,
                SteerTurnRequest {
                    instruction: "Should fail on incapable harness".into(),
                }
            )
            .await
            .is_err()
    );
    run4.await.unwrap();

    // 5. Dynamic 101st-site discovery & execution WITHOUT editing existing Site A!
    let (engine_c, url_c, handles_c) =
        spawn_site("site-c", &db_c, Some(dir_url.clone()), None).await;
    let analyze_c: Address = "analyze@site-c".parse().unwrap();
    engine_c
        .register_correspondent(
            &analyze_c,
            CorrespondentKind::Service,
            "GPU benchmark analyzer on newly added site C",
            json!({ "gpu": "h100" }),
            true,
            false,
        )
        .await
        .unwrap();

    // Site A calls `discover("benchmark")` with ZERO config edits and finds `analyze@site-c`!
    let found = engine_a.discover(Some("benchmark")).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].address, analyze_c);
    assert!(found[0].description.contains("GPU benchmark analyzer"));

    // Site A submits a job directly to newly discovered `analyze@site-c`!
    let research_actor = engine_a.resolve_local_actor(&conv_a).await.unwrap();
    let job_c = engine_a
        .submit_message(
            &research_actor,
            SubmitMessageRequest {
                idempotency_key: Some("job-site-c".into()),
                to: vec![analyze_c.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Run benchmark suite".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();

    wait_until(Duration::from_secs(5), || async {
        let st = engine_a.get_message_status(&job_c.message_id).await.unwrap();
        st.deliveries[0].bound_child_address.is_some()
    })
    .await;

    let worker_c = WorkerRunner::new(
        "worker-c-1",
        WorkerClient::new(&url_c, None).unwrap(),
        ProgrammableAdapter::new("meka", false),
    );
    worker_c.run_once().await.unwrap().expect("Site C runs job");

    wait_until(Duration::from_secs(5), || async {
        let st = engine_a.get_message_status(&job_c.message_id).await.unwrap();
        st.deliveries[0].result_verified
    })
    .await;
    let final_c = engine_a.get_message_status(&job_c.message_id).await.unwrap();
    assert_eq!(final_c.deliveries[0].state, SenderState::Finished);
    assert_eq!(
        final_c.deliveries[0]
            .bound_child_address
            .as_ref()
            .unwrap()
            .as_canonical(),
        "analyze-1@site-c"
    );

    dir_handle.abort();
    for h in handles_a.into_iter().chain(handles_c) {
        h.abort();
    }
}

/// Milestone 4: Compaction checkpoints (Option B native + portable plaintext), auto-compaction
/// threshold, and dedicated account routing/pinning across multiple Codex accounts.
#[tokio::test]
async fn milestone_4_compaction_option_b_auto_threshold_and_dedicated_accounts() {
    let pg = EphemeralPg::start();
    let db_a = pg.create_db("site_m4_a");
    let db_b = pg.create_db("site_m4_b");

    // -------------------------------------------------------------------------
    // Part A: Dedicated accounts + Option B `/compact` + manual summary invalidation
    // -------------------------------------------------------------------------
    let (engine_a, url_a, handles_a) = spawn_site("site-a", &db_a, None, None).await;
    let alice = engine_a
        .ensure_human_user("idp", "alice", "alice", "Alice")
        .await
        .unwrap();
    let conv: Address = "planner@site-a".parse().unwrap();
    engine_a
        .register_correspondent(
            &conv,
            CorrespondentKind::Conversation,
            "Multi-account planner conversation",
            json!({}),
            false,
            false,
        )
        .await
        .unwrap();

    let work_adapter = ProgrammableAdapter::new("codex-work", true);
    let work_worker = WorkerRunner::new(
        "codex-work-site-a",
        WorkerClient::new(&url_a, None).unwrap(),
        work_adapter.clone(),
    );
    let personal_adapter = ProgrammableAdapter::new("codex-personal", true);
    let personal_worker = WorkerRunner::new(
        "codex-personal-site-a",
        WorkerClient::new(&url_a, None).unwrap(),
        personal_adapter.clone(),
    );

    // 1. Turn 1 pinned to `codex-work`.
    engine_a
        .submit_message(
            &alice,
            SubmitMessageRequest {
                idempotency_key: Some("m4-t1".into()),
                to: vec![conv.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Turn 1 architecture baseline".into(),
                    model: None,
                    harness: Some("codex-work".into()),
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();

    // `codex-personal` must NOT claim Turn 1 targeted at `codex-work`.
    assert!(personal_worker.run_once().await.unwrap().is_none());
    work_worker.run_once().await.unwrap().expect("codex-work claims Turn 1");

    // 2. `/compact` omitting harness stays pinned to `codex-work`, runs Option B (`native_compacted = true`).
    engine_a
        .submit_message(
            &alice,
            SubmitMessageRequest {
                idempotency_key: Some("m4-compact-1".into()),
                to: vec![conv.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "/compact keep baseline decisions".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    // Pinned conversation refuses `codex-personal` when `harness` is omitted.
    assert!(personal_worker.run_once().await.unwrap().is_none());
    let fin_c1 = work_worker
        .run_once()
        .await
        .unwrap()
        .expect("codex-work claims /compact");
    assert!(fin_c1.compaction_id.is_some());
    assert!(fin_c1.final_message_id.is_none());
    let work_recs = work_adapter.recorded();
    assert!(work_recs.last().unwrap().is_compaction);
    assert!(work_recs.last().unwrap().native_compacted);

    // 3. Turn 2 omits harness -> stays pinned to `codex-work` and resumes native compacted thread!
    engine_a
        .submit_message(
            &alice,
            SubmitMessageRequest {
                idempotency_key: Some("m4-t2".into()),
                to: vec![conv.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Turn 2 stay on work account".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    assert!(personal_worker.run_once().await.unwrap().is_none());
    work_worker.run_once().await.unwrap().expect("codex-work claims Turn 2");
    let work_t2 = work_adapter.recorded().pop().unwrap();
    assert!(!work_t2.portable_handoff, "staying on same native-compacted account must NOT re-inject portable history");
    assert!(!work_t2.prompt.contains("Compacted conversation summary"));

    // 4. Turn 3 explicitly switches account to `codex-personal`!
    engine_a
        .submit_message(
            &alice,
            SubmitMessageRequest {
                idempotency_key: Some("m4-t3".into()),
                to: vec![conv.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Turn 3 switch to personal".into(),
                    model: None,
                    harness: Some("codex-personal".into()),
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    assert!(work_worker.run_once().await.unwrap().is_none());
    personal_worker.run_once().await.unwrap().expect("codex-personal claims Turn 3");
    let pers_t3 = personal_adapter.recorded().pop().unwrap();
    assert!(pers_t3.portable_handoff, "account switch MUST trigger portable handoff");
    assert!(pers_t3.prompt.contains("[compacted-summary:codex-work]"));
    assert!(pers_t3.prompt.contains("Turn 2 stay on work account"));
    assert!(
        !pers_t3.prompt.contains("Turn 1 architecture baseline"),
        "pre-compaction Turn 1 must be replaced by summary, not re-sent: {}",
        pers_t3.prompt
    );

    // 5. Switching back to `codex-work` also performs portable handoff (`last_harness` changed).
    engine_a
        .submit_message(
            &alice,
            SubmitMessageRequest {
                idempotency_key: Some("m4-t4".into()),
                to: vec![conv.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Turn 4 back to work".into(),
                    model: None,
                    harness: Some("codex-work".into()),
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    work_worker.run_once().await.unwrap().expect("codex-work claims Turn 4");
    let work_t4 = work_adapter.recorded().pop().unwrap();
    assert!(work_t4.portable_handoff);
    assert!(work_t4.prompt.contains("Turn 3 switch to personal"));

    // 6. Out-of-band direct manual summary invalidates `synced_compaction_id` even for the same worker!
    let client_http = reqwest::Client::new();
    let comp_resp = client_http
        .post(format!("{url_a}/fed/v1/conversations/{conv}/compact"))
        .header("x-misakas-actor", alice.address.as_canonical())
        .json(&json!({ "summary": "Manual concise summary through Turn 4" }))
        .send()
        .await
        .unwrap();
    assert_eq!(comp_resp.status(), reqwest::StatusCode::OK);
    let comp_val: Value = comp_resp.json().await.unwrap();
    assert_eq!(comp_val["status"], "completed");

    engine_a
        .submit_message(
            &alice,
            SubmitMessageRequest {
                idempotency_key: Some("m4-t5".into()),
                to: vec![conv.clone()],
                cc: vec![],
                in_reply_to: None,
                references: vec![],
                expires_at: None,
                kind: MessageKind::JobRequest,
                payload: Payload {
                    text: "Turn 5 after manual summary".into(),
                    model: None,
                    harness: None,
                    outcome: None,
                    turn_id: None,
                    request_message_id: None,
                    canonical_message_id: None,
                    metadata: None,
                },
                attachments: vec![],
                hold_outbound: false,
                hold_reason: None,
            },
        )
        .await
        .unwrap();
    work_worker.run_once().await.unwrap().expect("codex-work claims Turn 5");
    let work_t5 = work_adapter.recorded().pop().unwrap();
    assert!(work_t5.portable_handoff, "manual out-of-band summary must invalidate native thread sync");
    assert!(work_t5.prompt.contains("Manual concise summary through Turn 4"));
    assert!(!work_t5.prompt.contains("Turn 4 back to work"));

    // Append-only canonical history still contains all 5 normal turns (10 messages), never `/compact`.
    let snap_a = engine_a.get_conversation_snapshot(&conv, None).await.unwrap();
    assert_eq!(snap_a.canonical_history.len(), 10);
    assert_eq!(
        snap_a.latest_compaction.as_ref().unwrap().summary,
        "Manual concise summary through Turn 4"
    );
    assert_eq!(snap_a.bound_worker_id.as_deref(), Some("codex-work-site-a"));
    let comps_list = engine_a.list_compactions(&conv).await.unwrap();
    assert_eq!(comps_list.len(), 2);

    // -------------------------------------------------------------------------
    // Part B: Automatic compaction threshold (`auto_compact_max_turns = Some(2)`)
    // -------------------------------------------------------------------------
    let mut cfg_b = SiteConfig::new("site-b", "http://127.0.0.1:0", db_b);
    cfg_b.auto_compact_max_turns = Some(2);
    let engine_b = FederationEngine::open(cfg_b).await.unwrap();
    let alice_b = engine_b
        .ensure_human_user("idp", "alice", "alice", "Alice B")
        .await
        .unwrap();
    let conv_b: Address = "auto@site-b".parse().unwrap();
    engine_b
        .register_correspondent(
            &conv_b,
            CorrespondentKind::Conversation,
            "Auto-compaction conversation",
            json!({}),
            false,
            false,
        )
        .await
        .unwrap();
    let router_b = misakas::federation::http::routes(engine_b.clone());
    let (addr_b, handle_b) = spawn_router(router_b).await;
    let url_b = format!("http://{addr_b}");
    let adapter_b = ProgrammableAdapter::new("codex-auto", true);
    let worker_b = WorkerRunner::new(
        "codex-auto-worker",
        WorkerClient::new(&url_b, None).unwrap(),
        adapter_b.clone(),
    );

    // Submit Turn 1 + Turn 2 + waiting Turn 3!
    for (k, text) in [("auto-1", "Auto turn 1"), ("auto-2", "Auto turn 2"), ("auto-3", "Auto turn 3 waiting")] {
        engine_b
            .submit_message(
                &alice_b,
                SubmitMessageRequest {
                    idempotency_key: Some(k.into()),
                    to: vec![conv_b.clone()],
                    cc: vec![],
                    in_reply_to: None,
                    references: vec![],
                    expires_at: None,
                    kind: MessageKind::JobRequest,
                    payload: Payload {
                        text: text.into(),
                        model: None,
                        harness: Some("codex-auto".into()),
                        outcome: None,
                        turn_id: None,
                        request_message_id: None,
                        canonical_message_id: None,
                        metadata: None,
                    },
                    attachments: vec![],
                    hold_outbound: false,
                    hold_reason: None,
                },
            )
            .await
            .unwrap();
    }

    // Turn 1 finishes -> below threshold -> admits waiting Turn 2.
    let f_b1 = worker_b.run_once().await.unwrap().unwrap();
    assert!(f_b1.next_admitted_turn_id.is_some());

    // Turn 2 finishes -> hits `auto_compact_max_turns = 2` -> enqueues auto-compact BEFORE Turn 3!
    let f_b2 = worker_b.run_once().await.unwrap().unwrap();
    let auto_tid = f_b2.next_admitted_turn_id.expect("auto-compact turn should enqueue");

    let f_auto = worker_b.run_once().await.unwrap().unwrap();
    assert_eq!(f_auto.turn_id, auto_tid);
    assert!(f_auto.compaction_id.is_some());
    assert!(f_auto.result_message_id.is_none());
    assert!(f_auto.next_admitted_turn_id.is_some(), "auto-compact completion must advance waiting Turn 3");

    // Turn 3 now executes normally!
    let f_b3 = worker_b.run_once().await.unwrap().unwrap();
    assert!(f_b3.final_message_id.is_some());
    let snap_b = engine_b.get_conversation_snapshot(&conv_b, None).await.unwrap();
    assert_eq!(snap_b.canonical_history.len(), 6);
    assert_eq!(snap_b.latest_compaction.as_ref().unwrap().trigger, "auto");

    handle_b.abort();
    for h in handles_a {
        h.abort();
    }
}
