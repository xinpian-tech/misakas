//! Worker execution contract, fenced leases, reconciliation, turn-bound steering,
//! portable canonical history, and atomic outcome publication (`docs/harness-design.md` Section 5).

use crate::federation::FederationEngine;
use crate::federation::mail::{PeerInboxPayload, store_attachments_tx, verify_attachments};
use crate::federation::types::{
    Actor, Address, AttachmentManifest, AttachmentUpload, CorrespondentKind, ENVELOPE_VERSION,
    Envelope, FedError, FedResult, MessageKind, Payload, TurnOutcome,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::str::FromStr;
use tokio_postgres::GenericClient;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimTurnRequest {
    pub worker_id: String,
    pub harness: String,
    #[serde(default)]
    pub supports_steer: bool,
    #[serde(default = "default_lease_seconds")]
    pub lease_seconds: i64,
    /// Optional conversation filter (e.g. worker scoped to a specific conversation).
    #[serde(default)]
    pub conversation_address: Option<Address>,
}

fn default_lease_seconds() -> i64 {
    30
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalMessage {
    pub seq: i64,
    pub id: Uuid,
    pub turn_id: Option<Uuid>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    pub content: String,
    #[serde(default)]
    pub artifacts: Vec<AttachmentManifest>,
    pub created_at: DateTime<Utc>,
}

fn default_turn_kind() -> String {
    "normal".into()
}

/// Durable compaction checkpoint committed to `fed_compactions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionRecord {
    pub seq: i64,
    pub id: Uuid,
    pub through_seq: i64,
    pub summary: String,
    pub trigger: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by_harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by_worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactConversationRequest {
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub through_seq: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactConversationResponse {
    pub conversation_address: Address,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimedTurn {
    pub turn_id: Uuid,
    pub attempt_id: Uuid,
    pub conversation_address: Address,
    pub origin_site: String,
    pub origin_message_id: String,
    #[serde(default = "default_turn_kind")]
    pub turn_kind: String,
    pub input_snapshot: Value,
    pub canonical_history: Vec<CanonicalMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_compaction: Option<CompactionRecord>,
    pub harness_binding: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_harness: Option<String>,
    pub lease_expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchAck {
    pub attempt_id: Uuid,
    pub turn_id: Uuid,
    pub dispatched_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenewLeaseRequest {
    #[serde(default = "default_lease_seconds")]
    pub lease_seconds: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnSteerDirective {
    pub id: Uuid,
    pub turn_id: Uuid,
    pub attempt_id: Uuid,
    pub instruction: String,
    pub requested_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenewLeaseResponse {
    pub attempt_id: Uuid,
    pub lease_expires_at: DateTime<Utc>,
    pub cancel_requested: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    pub steers: Vec<TurnSteerDirective>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointRequest {
    pub kind: String,
    pub payload: Value,
    #[serde(default)]
    pub harness_binding: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointResponse {
    pub seq: i64,
    pub turn_id: Uuid,
    pub attempt_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinishTurnRequest {
    pub outcome: TurnOutcome,
    pub final_text: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub harness_binding: Option<Value>,
    /// True when the native harness also compacted its active thread/session (`encrypted_content`
    /// or native Meka summary) and `harness_binding` still corresponds to `latest_compaction`.
    #[serde(default)]
    pub native_compacted: bool,
    /// Only declared artifacts are attached to the published terminal Result.
    #[serde(default)]
    pub declared_artifacts: Vec<AttachmentUpload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinishTurnResponse {
    pub turn_id: Uuid,
    pub attempt_id: Uuid,
    pub outcome: TurnOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_message_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_admitted_turn_id: Option<Uuid>,
    pub idempotent_replay: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconcileTurnRequest {
    pub outcome: TurnOutcome,
    pub final_text: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub declared_artifacts: Vec<AttachmentUpload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteerTurnRequest {
    pub instruction: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelTurnRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnEventRecord {
    pub seq: i64,
    pub turn_id: Uuid,
    pub attempt_id: Uuid,
    pub kind: String,
    pub payload: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationSnapshot {
    pub conversation_address: Address,
    pub watermark: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_turn_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_turn_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_compaction: Option<CompactionRecord>,
    pub canonical_history: Vec<CanonicalMessage>,
    pub events: Vec<TurnEventRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseSweepSummary {
    pub requeued_before_dispatch: u64,
    pub moved_to_reconciling: u64,
}

struct CommittedOutcome {
    final_message_id: Option<Uuid>,
    result_message_id: Option<String>,
    compaction_id: Option<Uuid>,
    next_admitted_turn_id: Option<Uuid>,
    remote_enqueued: bool,
    finish_seq: i64,
    compaction_event: Option<(i64, Value)>,
}

impl FederationEngine {
    /// Claim one eligible queued turn in a short PostgreSQL transaction.
    ///
    /// - Requeues expired pre-dispatch leases first so stalled claims recover promptly.
    /// - Creates a fresh `attempt_id` and database-time lease (`now() + lease_seconds`).
    /// - Returns the pinned `input_snapshot` and portable `canonical_history`.
    pub async fn claim_turn(&self, req: ClaimTurnRequest) -> FedResult<Option<ClaimedTurn>> {
        if req.worker_id.trim().is_empty() || req.harness.trim().is_empty() {
            return Err(FedError::BadRequest(
                "worker_id and harness must be non-empty".into(),
            ));
        }
        let lease_secs = req.lease_seconds.clamp(1, 3600) as f64;
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        // Sweep expired leases before claiming.
        Self::sweep_expired_leases_tx(&tx, self.site_id()).await?;

        // Claim the oldest queued turn whose explicit harness (or conversation's pinned
        // `last_harness` when `payload.harness` is omitted) matches this worker.
        let conv_filter = req
            .conversation_address
            .as_ref()
            .map(Address::as_canonical);
        let turn_row = tx
            .query_opt(
                "SELECT t.id, t.conversation_address, t.origin_site, t.origin_message_id,
                        t.input_snapshot, t.turn_kind, c.harness_binding, c.last_harness
                 FROM fed_turns t
                 JOIN fed_correspondents c
                   ON c.site_id = t.site_id AND c.address = t.conversation_address
                 WHERE t.site_id = $1
                   AND t.status = 'queued'
                   AND ($2::text IS NULL OR t.conversation_address = $2)
                   AND (
                       CASE
                           WHEN t.input_snapshot->'payload'->>'harness' IS NOT NULL
                               THEN t.input_snapshot->'payload'->>'harness' = $3
                           WHEN c.last_harness IS NOT NULL
                               THEN c.last_harness = $3
                           ELSE true
                       END
                   )
                 ORDER BY t.created_at ASC
                 LIMIT 1
                 FOR UPDATE OF t SKIP LOCKED",
                &[&self.site_id(), &conv_filter, &req.harness],
            )
            .await?;

        let Some(turn_row) = turn_row else {
            tx.commit().await?;
            return Ok(None);
        };

        let turn_id: Uuid = turn_row.get(0);
        let conv_str: String = turn_row.get(1);
        let origin_site: String = turn_row.get(2);
        let origin_message_id: String = turn_row.get(3);
        let input_snapshot: Value = turn_row.get(4);
        let turn_kind: String = turn_row.get(5);
        let harness_binding: Value = turn_row.get(6);
        let last_harness: Option<String> = turn_row.get(7);

        let attempt_id = Uuid::new_v4();
        let lease_expires_at: DateTime<Utc> = tx
            .query_one(
                "INSERT INTO fed_turn_attempts
                    (id, turn_id, site_id, worker_id, harness, supports_steer,
                     lease_expires_at, status)
                 VALUES ($1, $2, $3, $4, $5, $6, now() + ($7 * interval '1 second'), 'claimed')
                 RETURNING lease_expires_at",
                &[
                    &attempt_id,
                    &turn_id,
                    &self.site_id(),
                    &req.worker_id,
                    &req.harness,
                    &req.supports_steer,
                    &lease_secs,
                ],
            )
            .await?
            .get(0);

        tx.execute(
            "UPDATE fed_turns
             SET status = 'claimed', current_attempt_id = $2, updated_at = now()
             WHERE id = $1",
            &[&turn_id, &attempt_id],
        )
        .await?;

        let latest_compaction =
            Self::fetch_latest_compaction_q(&tx, self.site_id(), &conv_str).await?;

        let hist_rows = tx
            .query(
                "SELECT seq, id, turn_id, role, harness, content, artifacts, created_at
                 FROM fed_canonical_history
                 WHERE site_id = $1 AND conversation_address = $2
                 ORDER BY seq ASC",
                &[&self.site_id(), &conv_str],
            )
            .await?;

        let mut canonical_history = Vec::with_capacity(hist_rows.len());
        for row in hist_rows {
            let atts_val: Value = row.get(6);
            let artifacts: Vec<AttachmentManifest> =
                serde_json::from_value(atts_val).unwrap_or_default();
            canonical_history.push(CanonicalMessage {
                seq: row.get(0),
                id: row.get(1),
                turn_id: row.get(2),
                role: row.get(3),
                harness: row.get(4),
                content: row.get(5),
                artifacts,
                created_at: row.get(7),
            });
        }

        tx.commit().await?;
        Ok(Some(ClaimedTurn {
            turn_id,
            attempt_id,
            conversation_address: Address::from_str(&conv_str)?,
            origin_site,
            origin_message_id,
            turn_kind,
            input_snapshot,
            canonical_history,
            latest_compaction,
            harness_binding,
            last_harness,
            lease_expires_at,
        }))
    }

    /// Record pre-invocation dispatch marker BEFORE calling the native harness!
    ///
    /// Section 5: "Before invoking the harness, record that dispatch may occur. If a lease expires
    /// before that point, requeue; afterwards, reconcile against the original execution."
    pub async fn mark_dispatched(&self, attempt_id: Uuid) -> FedResult<DispatchAck> {
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        let row = tx
            .query_opt(
                "SELECT a.turn_id, a.status, a.dispatched_at, a.lease_expires_at <= now(),
                        t.current_attempt_id
                 FROM fed_turn_attempts a
                 JOIN fed_turns t ON t.id = a.turn_id
                 WHERE a.site_id = $1 AND a.id = $2
                 FOR UPDATE OF a, t",
                &[&self.site_id(), &attempt_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Attempt {attempt_id} not found")))?;

        let turn_id: Uuid = row.get(0);
        let attempt_status: String = row.get(1);
        let already_dispatched: Option<DateTime<Utc>> = row.get(2);
        let lease_expired: bool = row.get(3);
        let current_attempt_id: Option<Uuid> = row.get(4);

        if current_attempt_id != Some(attempt_id) {
            return Err(FedError::conflict(
                "Attempt is fenced: no longer the active attempt for this turn",
            ));
        }
        if let Some(ts) = already_dispatched {
            tx.commit().await?;
            return Ok(DispatchAck {
                attempt_id,
                turn_id,
                dispatched_at: ts,
            });
        }
        if lease_expired || attempt_status != "claimed" {
            return Err(FedError::conflict(
                "Lease expired before dispatch; attempt fenced and cannot invoke harness",
            ));
        }

        let dispatched_at: DateTime<Utc> = tx
            .query_one(
                "UPDATE fed_turn_attempts
                 SET dispatched_at = now(), status = 'dispatched'
                 WHERE id = $1
                 RETURNING dispatched_at",
                &[&attempt_id],
            )
            .await?
            .get(0);

        tx.execute(
            "UPDATE fed_turns SET status = 'running', updated_at = now() WHERE id = $1",
            &[&turn_id],
        )
        .await?;

        tx.commit().await?;
        Ok(DispatchAck {
            attempt_id,
            turn_id,
            dispatched_at,
        })
    }

    /// Renew an attempt's database-time lease and fetch pending cancellation / turn-bound steers.
    pub async fn renew_lease(
        &self,
        attempt_id: Uuid,
        req: RenewLeaseRequest,
    ) -> FedResult<RenewLeaseResponse> {
        let lease_secs = req.lease_seconds.clamp(1, 3600) as f64;
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        let row = tx
            .query_opt(
                "SELECT a.turn_id, a.status, a.lease_expires_at <= now(),
                        t.current_attempt_id, t.cancel_requested_at IS NOT NULL, t.cancel_reason
                 FROM fed_turn_attempts a
                 JOIN fed_turns t ON t.id = a.turn_id
                 WHERE a.site_id = $1 AND a.id = $2
                 FOR UPDATE OF a, t",
                &[&self.site_id(), &attempt_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Attempt {attempt_id} not found")))?;

        let turn_id: Uuid = row.get(0);
        let status: String = row.get(1);
        let expired: bool = row.get(2);
        let current_attempt: Option<Uuid> = row.get(3);
        let cancel_requested: bool = row.get(4);
        let cancel_reason: Option<String> = row.get(5);

        if current_attempt != Some(attempt_id)
            || !matches!(status.as_str(), "claimed" | "dispatched")
            || expired
        {
            return Err(FedError::conflict(
                "Attempt lease is expired or fenced by a newer attempt",
            ));
        }

        let lease_expires_at: DateTime<Utc> = tx
            .query_one(
                "UPDATE fed_turn_attempts
                 SET lease_expires_at = now() + ($2 * interval '1 second')
                 WHERE id = $1
                 RETURNING lease_expires_at",
                &[&attempt_id, &lease_secs],
            )
            .await?
            .get(0);

        // Fetch and mark delivered any pending turn-bound steers for THIS exact (turn_id, attempt_id).
        let steer_rows = tx
            .query(
                "UPDATE fed_turn_steers
                 SET delivered_at = now()
                 WHERE site_id = $1 AND turn_id = $2 AND attempt_id = $3 AND delivered_at IS NULL
                 RETURNING id, turn_id, attempt_id, instruction, requested_by, created_at",
                &[&self.site_id(), &turn_id, &attempt_id],
            )
            .await?;

        let steers = steer_rows
            .into_iter()
            .map(|r| TurnSteerDirective {
                id: r.get(0),
                turn_id: r.get(1),
                attempt_id: r.get(2),
                instruction: r.get(3),
                requested_by: r.get(4),
                created_at: r.get(5),
            })
            .collect();

        tx.commit().await?;
        Ok(RenewLeaseResponse {
            attempt_id,
            lease_expires_at,
            cancel_requested,
            cancel_reason,
            steers,
        })
    }

    /// Append a fenced durable checkpoint event (with monotonic watermark) and optional harness binding.
    pub async fn checkpoint(
        &self,
        attempt_id: Uuid,
        req: CheckpointRequest,
    ) -> FedResult<CheckpointResponse> {
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        let row = tx
            .query_opt(
                "SELECT a.turn_id, a.status, t.current_attempt_id, t.conversation_address
                 FROM fed_turn_attempts a
                 JOIN fed_turns t ON t.id = a.turn_id
                 WHERE a.site_id = $1 AND a.id = $2
                 FOR UPDATE OF a, t",
                &[&self.site_id(), &attempt_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Attempt {attempt_id} not found")))?;

        let turn_id: Uuid = row.get(0);
        let status: String = row.get(1);
        let current_attempt: Option<Uuid> = row.get(2);
        let conv_addr: String = row.get(3);

        if current_attempt != Some(attempt_id)
            || !matches!(status.as_str(), "claimed" | "dispatched")
        {
            return Err(FedError::conflict(
                "Attempt is fenced; checkpoint rejected",
            ));
        }

        let seq: i64 = tx
            .query_one(
                "INSERT INTO fed_turn_events
                    (site_id, conversation_address, turn_id, attempt_id, kind, payload)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 RETURNING seq",
                &[
                    &self.site_id(),
                    &conv_addr,
                    &turn_id,
                    &attempt_id,
                    &req.kind,
                    &req.payload,
                ],
            )
            .await?
            .get(0);

        if let Some(binding) = &req.harness_binding {
            tx.execute(
                "UPDATE fed_turn_attempts SET binding_snapshot = $2 WHERE id = $1",
                &[&attempt_id, binding],
            )
            .await?;
            tx.execute(
                "UPDATE fed_correspondents
                 SET harness_binding = harness_binding || $3, updated_at = now()
                 WHERE site_id = $1 AND address = $2",
                &[&self.site_id(), &conv_addr, binding],
            )
            .await?;
        }

        tx.commit().await?;
        self.publish_live_event(&conv_addr, seq, turn_id, &req.kind, &req.payload);
        Ok(CheckpointResponse {
            seq,
            turn_id,
            attempt_id,
        })
    }

    /// Finish a turn and atomically publish ONE terminal Result outcome.
    ///
    /// Section 5:
    /// - Fenced to `current_attempt_id == attempt_id`.
    /// - An identical finish retry returns the committed outcome (idempotent!).
    /// - Commits final canonical content, outcome, and terminal `Result` outbox/local deliveries
    ///   in the SAME PostgreSQL transaction.
    /// - Uses Reply All rules (and omits parent service address when child replies for a service).
    /// - Only declared artifacts are attached.
    /// - On the local Studio path (local human sender), references the final canonical message
    ///   already displayed rather than duplicating the answer.
    /// - Invokes `try_admit_next` for the conversation so waiting requests advance.
    pub async fn finish_turn(
        &self,
        attempt_id: Uuid,
        req: FinishTurnRequest,
    ) -> FedResult<FinishTurnResponse> {
        let verified_atts = verify_attachments(&req.declared_artifacts, None)?;
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        let row = tx
            .query_opt(
                "SELECT a.turn_id, a.status, a.harness, a.worker_id,
                        t.current_attempt_id, t.status, t.conversation_address,
                        t.origin_site, t.origin_message_id, t.turn_kind,
                        t.request_id, t.input_snapshot, t.final_message_id, t.result_message_id
                 FROM fed_turn_attempts a
                 JOIN fed_turns t ON t.id = a.turn_id
                 WHERE a.site_id = $1 AND a.id = $2
                 FOR UPDATE OF a, t",
                &[&self.site_id(), &attempt_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Attempt {attempt_id} not found")))?;

        let turn_id: Uuid = row.get(0);
        let attempt_status: String = row.get(1);
        let harness: String = row.get(2);
        let attempt_worker_id: String = row.get(3);
        let current_attempt: Option<Uuid> = row.get(4);
        let turn_status: String = row.get(5);
        let conv_addr_str: String = row.get(6);
        let origin_site: String = row.get(7);
        let origin_message_id: String = row.get(8);
        let turn_kind: String = row.get(9);
        let request_id: Option<Uuid> = row.get(10);
        let input_snapshot: Value = row.get(11);
        let existing_final_msg: Option<Uuid> = row.get(12);
        let existing_result_msg: Option<String> = row.get(13);

        if current_attempt != Some(attempt_id) {
            return Err(FedError::conflict(
                "Attempt is fenced: no longer the active attempt for this turn",
            ));
        }

        // Idempotent finish retry: if THIS attempt already committed a terminal outcome, return it!
        if matches!(
            turn_status.as_str(),
            "completed" | "failed" | "cancelled" | "uncertain"
        ) {
            let committed_outcome = TurnOutcome::from_str(&turn_status)?;
            if committed_outcome != req.outcome {
                return Err(FedError::conflict(format!(
                    "Turn already finished with outcome '{turn_status}', cannot finish with '{}'",
                    req.outcome.as_str()
                )));
            }
            let existing_compaction_id: Option<Uuid> = tx
                .query_opt(
                    "SELECT id FROM fed_compactions WHERE site_id = $1 AND turn_id = $2 LIMIT 1",
                    &[&self.site_id(), &turn_id],
                )
                .await?
                .map(|r| r.get(0));
            tx.commit().await?;
            return Ok(FinishTurnResponse {
                turn_id,
                attempt_id,
                outcome: committed_outcome,
                final_message_id: existing_final_msg,
                result_message_id: existing_result_msg,
                compaction_id: existing_compaction_id,
                next_admitted_turn_id: None,
                idempotent_replay: true,
            });
        }

        if !matches!(
            attempt_status.as_str(),
            "claimed" | "dispatched" | "expired_reconciling"
        ) {
            return Err(FedError::conflict(format!(
                "Attempt in status '{attempt_status}' cannot finish turn"
            )));
        }

        let committed = self
            .commit_terminal_outcome_tx(
                &tx,
                turn_id,
                Some(attempt_id),
                Some(attempt_worker_id.as_str()),
                &conv_addr_str,
                &origin_site,
                &origin_message_id,
                &turn_kind,
                request_id,
                &input_snapshot,
                &harness,
                req.outcome,
                &req.final_text,
                req.summary.as_deref(),
                req.harness_binding.as_ref(),
                req.native_compacted,
                &verified_atts,
                &req.declared_artifacts,
            )
            .await?;

        tx.commit().await?;
        if committed.remote_enqueued {
            self.notify_outbox();
        }
        if let Some((comp_seq, comp_payload)) = committed.compaction_event {
            self.publish_live_event(
                &conv_addr_str,
                comp_seq,
                turn_id,
                "context_compacted",
                &comp_payload,
            );
        }
        self.publish_live_event(
            &conv_addr_str,
            committed.finish_seq,
            turn_id,
            "turn_finished",
            &json!({
                "turn_id": turn_id,
                "outcome": req.outcome,
                "final_message_id": committed.final_message_id,
                "result_message_id": committed.result_message_id,
                "compaction_id": committed.compaction_id,
            }),
        );

        Ok(FinishTurnResponse {
            turn_id,
            attempt_id,
            outcome: req.outcome,
            final_message_id: committed.final_message_id,
            result_message_id: committed.result_message_id,
            compaction_id: committed.compaction_id,
            next_admitted_turn_id: committed.next_admitted_turn_id,
            idempotent_replay: false,
        })
    }

    /// Reconcile a turn whose lease expired AFTER dispatch (status = `reconciling`).
    ///
    /// Section 5: "afterwards, reconcile against the original execution. If the outcome cannot be
    /// determined, report **uncertain** rather than rerunning possible side effects."
    pub async fn reconcile_turn(
        &self,
        turn_id: Uuid,
        req: ReconcileTurnRequest,
    ) -> FedResult<FinishTurnResponse> {
        let verified_atts = verify_attachments(&req.declared_artifacts, None)?;
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        let row = tx
            .query_opt(
                "SELECT t.status, t.current_attempt_id, t.conversation_address,
                        t.origin_site, t.origin_message_id, t.turn_kind,
                        t.request_id, t.input_snapshot, a.harness, a.worker_id
                 FROM fed_turns t
                 LEFT JOIN fed_turn_attempts a ON a.id = t.current_attempt_id
                 WHERE t.site_id = $1 AND t.id = $2
                 FOR UPDATE OF t",
                &[&self.site_id(), &turn_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Turn {turn_id} not found")))?;

        let turn_status: String = row.get(0);
        let attempt_id: Uuid = row
            .get::<_, Option<Uuid>>(1)
            .unwrap_or_else(Uuid::new_v4);
        let conv_addr_str: String = row.get(2);
        let origin_site: String = row.get(3);
        let origin_message_id: String = row.get(4);
        let turn_kind: String = row.get(5);
        let request_id: Option<Uuid> = row.get(6);
        let input_snapshot: Value = row.get(7);
        let harness: String = row
            .get::<_, Option<String>>(8)
            .unwrap_or_else(|| "reconciler".into());
        let attempt_worker_id: Option<String> = row.get(9);

        if turn_status != "reconciling" {
            return Err(FedError::conflict(format!(
                "Turn {turn_id} is not in 'reconciling' state (status: {turn_status})"
            )));
        }

        let committed = self
            .commit_terminal_outcome_tx(
                &tx,
                turn_id,
                Some(attempt_id),
                attempt_worker_id.as_deref(),
                &conv_addr_str,
                &origin_site,
                &origin_message_id,
                &turn_kind,
                request_id,
                &input_snapshot,
                &harness,
                req.outcome,
                &req.final_text,
                req.summary.as_deref(),
                None,
                false,
                &verified_atts,
                &req.declared_artifacts,
            )
            .await?;

        tx.commit().await?;
        if committed.remote_enqueued {
            self.notify_outbox();
        }
        if let Some((comp_seq, comp_payload)) = committed.compaction_event {
            self.publish_live_event(
                &conv_addr_str,
                comp_seq,
                turn_id,
                "context_compacted",
                &comp_payload,
            );
        }
        self.publish_live_event(
            &conv_addr_str,
            committed.finish_seq,
            turn_id,
            "turn_finished",
            &json!({
                "turn_id": turn_id,
                "outcome": req.outcome,
                "final_message_id": committed.final_message_id,
                "result_message_id": committed.result_message_id,
                "compaction_id": committed.compaction_id,
            }),
        );

        Ok(FinishTurnResponse {
            turn_id,
            attempt_id,
            outcome: req.outcome,
            final_message_id: committed.final_message_id,
            result_message_id: committed.result_message_id,
            compaction_id: committed.compaction_id,
            next_admitted_turn_id: committed.next_admitted_turn_id,
            idempotent_replay: false,
        })
    }

    async fn fetch_latest_compaction_q(
        client: &impl GenericClient,
        site_id: &str,
        conv_addr: &str,
    ) -> FedResult<Option<CompactionRecord>> {
        let row = client
            .query_opt(
                "SELECT seq, id, through_seq, summary, trigger, created_by_harness,
                        created_by_worker_id, turn_id, created_at
                 FROM fed_compactions
                 WHERE site_id = $1 AND conversation_address = $2
                 ORDER BY seq DESC
                 LIMIT 1",
                &[&site_id, &conv_addr],
            )
            .await?;
        Ok(row.map(|r| CompactionRecord {
            seq: r.get(0),
            id: r.get(1),
            through_seq: r.get(2),
            summary: r.get(3),
            trigger: r.get(4),
            created_by_harness: r.get(5),
            created_by_worker_id: r.get(6),
            turn_id: r.get(7),
            created_at: r.get(8),
        }))
    }

    /// Manually trigger conversation compaction (`POST /fed/v1/conversations/{address}/compact`).
    ///
    /// - If `summary` is supplied directly, commits an append-only compaction checkpoint immediately
    ///   and clears `synced_compaction_id` so subsequent turns start fresh from the new summary.
    /// - Otherwise enqueues a fenced `compact` turn for the conversation's active/requested harness
    ///   (rejecting if no uncompacted history exists).
    pub async fn compact_conversation(
        &self,
        actor: &Actor,
        conversation_address: &Address,
        req: CompactConversationRequest,
    ) -> FedResult<CompactConversationResponse> {
        let conv_str = conversation_address.as_canonical();
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        let conv_row = tx
            .query_opt(
                "SELECT kind, last_harness
                 FROM fed_correspondents
                 WHERE site_id = $1 AND address = $2
                 FOR UPDATE",
                &[&self.site_id(), &conv_str],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Conversation {conv_str} not found")))?;
        let kind = CorrespondentKind::from_str(conv_row.get::<_, &str>(0))?;
        if kind != CorrespondentKind::Conversation {
            return Err(FedError::BadRequest(format!(
                "Address {conv_str} is a {}, not a conversation",
                kind.as_str()
            )));
        }
        let last_harness: Option<String> = conv_row.get(1);

        let active_exists: bool = tx
            .query_one(
                "SELECT EXISTS (
                    SELECT 1 FROM fed_turns
                    WHERE site_id = $1 AND conversation_address = $2
                      AND status IN ('queued', 'claimed', 'running', 'reconciling')
                )",
                &[&self.site_id(), &conv_str],
            )
            .await?
            .get(0);
        if active_exists {
            return Err(FedError::conflict(format!(
                "Conversation {conv_str} has an active turn; wait or cancel before compacting"
            )));
        }

        let last_through: i64 = tx
            .query_opt(
                "SELECT through_seq FROM fed_compactions
                 WHERE site_id = $1 AND conversation_address = $2
                 ORDER BY seq DESC LIMIT 1",
                &[&self.site_id(), &conv_str],
            )
            .await?
            .map(|r| r.get(0))
            .unwrap_or(0);

        let max_seq: i64 = tx
            .query_one(
                "SELECT COALESCE(MAX(seq), 0)::bigint
                 FROM fed_canonical_history
                 WHERE site_id = $1 AND conversation_address = $2",
                &[&self.site_id(), &conv_str],
            )
            .await?
            .get(0);
        let target_through = req.through_seq.unwrap_or(max_seq).min(max_seq);

        if let Some(summary) = req.summary {
            if summary.trim().is_empty() {
                return Err(FedError::BadRequest(
                    "Explicit compaction summary must not be empty".into(),
                ));
            }
            let ev_turn_id = Uuid::new_v4();
            let ev_snapshot = json!({
                "turn_kind": "compact",
                "trigger": "manual",
                "requested_by": actor.address.as_canonical(),
                "through_seq": target_through,
                "explicit_summary": true,
            });
            tx.execute(
                "INSERT INTO fed_turns
                    (id, site_id, conversation_address, request_id, origin_site, origin_message_id,
                     input_snapshot, included_delivery_seqs, mailbox_cursor_after, turn_kind,
                     status, outcome_summary, finished_at)
                 VALUES ($1, $2, $3, NULL, $4, $5, $6, '{}', 0, 'compact', 'completed', $7, now())",
                &[
                    &ev_turn_id,
                    &self.site_id(),
                    &conv_str,
                    &self.site_id(),
                    &format!("compact-{ev_turn_id}"),
                    &ev_snapshot,
                    &summary,
                ],
            )
            .await?;

            let cid = Uuid::new_v4();
            let comp_row = tx
                .query_one(
                    "INSERT INTO fed_compactions
                        (id, site_id, conversation_address, through_seq, summary, trigger, created_by_harness, turn_id)
                     VALUES ($1, $2, $3, $4, $5, 'manual', $6, $7)
                     RETURNING seq, created_at",
                    &[
                        &cid,
                        &self.site_id(),
                        &conv_str,
                        &target_through,
                        &summary,
                        &req.harness,
                        &Some(ev_turn_id),
                    ],
                )
                .await?;
            let compaction = CompactionRecord {
                seq: comp_row.get(0),
                id: cid,
                through_seq: target_through,
                summary,
                trigger: "manual".into(),
                created_by_harness: req.harness,
                created_by_worker_id: None,
                turn_id: Some(ev_turn_id),
                created_at: comp_row.get(1),
            };

            // Out-of-band summary invalidates any native thread's synced compaction pointer.
            tx.execute(
                "UPDATE fed_correspondents
                 SET harness_binding = harness_binding - 'synced_compaction_id', updated_at = now()
                 WHERE site_id = $1 AND address = $2",
                &[&self.site_id(), &conv_str],
            )
            .await?;

            let ev_payload = json!({
                "compaction_id": compaction.id,
                "through_seq": compaction.through_seq,
                "trigger": compaction.trigger,
                "native_compacted": false,
            });
            let ev_seq: i64 = tx
                .query_one(
                    "INSERT INTO fed_turn_events
                        (site_id, conversation_address, turn_id, attempt_id, kind, payload)
                     VALUES ($1, $2, $3, $3, 'context_compacted', $4)
                     RETURNING seq",
                    &[&self.site_id(), &conv_str, &ev_turn_id, &ev_payload],
                )
                .await?
                .get(0);

            tx.commit().await?;
            self.publish_live_event(&conv_str, ev_seq, ev_turn_id, "context_compacted", &ev_payload);

            return Ok(CompactConversationResponse {
                conversation_address: conversation_address.clone(),
                status: "completed".into(),
                compaction: Some(compaction),
                turn_id: None,
            });
        }

        if target_through <= last_through {
            return Err(FedError::BadRequest(
                "No uncompacted canonical history to compact".into(),
            ));
        }

        let effective_harness = req.harness.or(last_harness);
        let turn_id = Uuid::new_v4();
        let snapshot = json!({
            "turn_kind": "compact",
            "trigger": "manual",
            "requested_by": actor.address.as_canonical(),
            "through_seq": target_through,
            "instructions": req.instructions,
            "payload": {
                "text": "/compact",
                "harness": effective_harness,
            },
        });
        tx.execute(
            "INSERT INTO fed_turns
                (id, site_id, conversation_address, request_id, origin_site, origin_message_id,
                 input_snapshot, included_delivery_seqs, mailbox_cursor_after, turn_kind, status)
             VALUES ($1, $2, $3, NULL, $4, $5, $6, '{}', 0, 'compact', 'queued')",
            &[
                &turn_id,
                &self.site_id(),
                &conv_str,
                &self.site_id(),
                &format!("compact-{turn_id}"),
                &snapshot,
            ],
        )
        .await?;
        tx.commit().await?;

        Ok(CompactConversationResponse {
            conversation_address: conversation_address.clone(),
            status: "queued".into(),
            compaction: None,
            turn_id: Some(turn_id),
        })
    }

    pub async fn list_compactions(
        &self,
        conversation_address: &Address,
    ) -> FedResult<Vec<CompactionRecord>> {
        let client = self.db.connect().await?;
        let conv_str = conversation_address.as_canonical();
        let exists: bool = client
            .query_one(
                "SELECT EXISTS (
                    SELECT 1 FROM fed_correspondents WHERE site_id = $1 AND address = $2
                )",
                &[&self.site_id(), &conv_str],
            )
            .await?
            .get(0);
        if !exists {
            return Err(FedError::NotFound(format!(
                "Conversation {conv_str} not found"
            )));
        }
        let rows = client
            .query(
                "SELECT seq, id, through_seq, summary, trigger, created_by_harness,
                        created_by_worker_id, turn_id, created_at
                 FROM fed_compactions
                 WHERE site_id = $1 AND conversation_address = $2
                 ORDER BY seq ASC",
                &[&self.site_id(), &conv_str],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| CompactionRecord {
                seq: r.get(0),
                id: r.get(1),
                through_seq: r.get(2),
                summary: r.get(3),
                trigger: r.get(4),
                created_by_harness: r.get(5),
                created_by_worker_id: r.get(6),
                turn_id: r.get(7),
                created_at: r.get(8),
            })
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_terminal_outcome_tx(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        turn_id: Uuid,
        attempt_id: Option<Uuid>,
        attempt_worker_id: Option<&str>,
        conv_addr_str: &str,
        origin_site: &str,
        origin_message_id: &str,
        turn_kind: &str,
        request_id: Option<Uuid>,
        input_snapshot: &Value,
        harness: &str,
        outcome: TurnOutcome,
        final_text: &str,
        summary: Option<&str>,
        harness_binding: Option<&Value>,
        native_compacted: bool,
        verified_atts: &[crate::federation::mail::VerifiedAttachment],
        raw_uploads: &[AttachmentUpload],
    ) -> FedResult<CommittedOutcome> {
        store_attachments_tx(tx, self.site_id(), verified_atts).await?;
        let manifests: Vec<AttachmentManifest> =
            verified_atts.iter().map(|a| a.manifest.clone()).collect();
        let manifests_json = serde_json::to_value(&manifests).map_err(anyhow::Error::from)?;

        let event_attempt = attempt_id.unwrap_or(turn_id);
        let mut final_message_id: Option<Uuid> = None;
        let mut compaction_id: Option<Uuid> = None;
        let mut compaction_event: Option<(i64, Value)> = None;
        let mut compact_through_seq: Option<i64> = None;

        if turn_kind == "compact" {
            if outcome == TurnOutcome::Completed {
                let through_seq = match input_snapshot.get("through_seq").and_then(Value::as_i64) {
                    Some(s) => s,
                    None => tx
                        .query_one(
                            "SELECT COALESCE(MAX(seq), 0)::bigint
                             FROM fed_canonical_history
                             WHERE site_id = $1 AND conversation_address = $2",
                            &[&self.site_id(), &conv_addr_str],
                        )
                        .await?
                        .get(0),
                };
                compact_through_seq = Some(through_seq);
                let trigger = input_snapshot
                    .get("trigger")
                    .and_then(Value::as_str)
                    .unwrap_or("manual");
                let cid = Uuid::new_v4();
                tx.execute(
                    "INSERT INTO fed_compactions
                        (id, site_id, conversation_address, through_seq, summary, trigger,
                         created_by_harness, created_by_worker_id, turn_id)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                    &[
                        &cid,
                        &self.site_id(),
                        &conv_addr_str,
                        &through_seq,
                        &final_text,
                        &trigger,
                        &Some(harness),
                        &attempt_worker_id,
                        &Some(turn_id),
                    ],
                )
                .await?;
                compaction_id = Some(cid);

                let incoming_binding = harness_binding.cloned().unwrap_or_else(|| json!({}));
                if native_compacted {
                    let mut sync_patch = json!({
                        "synced_compaction_id": cid.to_string(),
                        "bound_harness": harness,
                    });
                    if let Some(wid) = attempt_worker_id {
                        sync_patch["bound_worker_id"] = json!(wid);
                    }
                    tx.execute(
                        "UPDATE fed_correspondents
                         SET last_harness = $3,
                             harness_binding = harness_binding || $4 || $5,
                             updated_at = now()
                         WHERE site_id = $1 AND address = $2",
                        &[
                            &self.site_id(),
                            &conv_addr_str,
                            &harness,
                            &incoming_binding,
                            &sync_patch,
                        ],
                    )
                    .await?;
                } else {
                    tx.execute(
                        "UPDATE fed_correspondents
                         SET last_harness = CASE WHEN $3 = 'reconciler' THEN last_harness ELSE $3 END,
                             harness_binding = (harness_binding || $4) - 'synced_compaction_id',
                             updated_at = now()
                         WHERE site_id = $1 AND address = $2",
                        &[&self.site_id(), &conv_addr_str, &harness, &incoming_binding],
                    )
                    .await?;
                }

                let comp_ev_payload = json!({
                    "compaction_id": cid,
                    "through_seq": through_seq,
                    "trigger": trigger,
                    "native_compacted": native_compacted,
                });
                let comp_seq: i64 = tx
                    .query_one(
                        "INSERT INTO fed_turn_events
                            (site_id, conversation_address, turn_id, attempt_id, kind, payload)
                         VALUES ($1, $2, $3, $4, 'context_compacted', $5)
                         RETURNING seq",
                        &[
                            &self.site_id(),
                            &conv_addr_str,
                            &turn_id,
                            &event_attempt,
                            &comp_ev_payload,
                        ],
                    )
                    .await?
                    .get(0);
                compaction_event = Some((comp_seq, comp_ev_payload));
            }
        } else {
            // 1. Commit final canonical assistant message to PostgreSQL portable history.
            let msg_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO fed_canonical_history
                    (id, site_id, conversation_address, turn_id, role, harness, content, artifacts)
                 VALUES ($1, $2, $3, $4, 'assistant', $5, $6, $7)",
                &[
                    &msg_id,
                    &self.site_id(),
                    &conv_addr_str,
                    &turn_id,
                    &harness,
                    &final_text,
                    &manifests_json,
                ],
            )
            .await?;
            final_message_id = Some(msg_id);

            // Update conversation harness tracking & binding.
            if let Some(binding) = harness_binding {
                tx.execute(
                    "UPDATE fed_correspondents
                     SET last_harness = $3, harness_binding = harness_binding || $4, updated_at = now()
                     WHERE site_id = $1 AND address = $2",
                    &[&self.site_id(), &conv_addr_str, &harness, binding],
                )
                .await?;
            } else {
                tx.execute(
                    "UPDATE fed_correspondents
                     SET last_harness = $3, updated_at = now()
                     WHERE site_id = $1 AND address = $2",
                    &[&self.site_id(), &conv_addr_str, &harness],
                )
                .await?;
            }
        }

        // 2. Build and publish ONE terminal Result envelope (unless this was an out-of-band
        //    `/compact` or auto-compaction turn with `request_id = None`).
        let mut result_message_id: Option<String> = None;
        let mut remote_enqueued = false;
        if turn_kind == "normal" || request_id.is_some() {
            let conv_addr = Address::from_str(conv_addr_str)?;
            let parent_service_str: Option<String> = tx
                .query_one(
                    "SELECT parent_service_address FROM fed_correspondents
                     WHERE site_id = $1 AND address = $2",
                    &[&self.site_id(), &conv_addr_str],
                )
                .await?
                .get(0);
            let parent_service = parent_service_str
                .as_deref()
                .map(Address::from_str)
                .transpose()?;

            let orig_env_json: Value = tx
                .query_one(
                    "SELECT envelope_json FROM fed_envelopes
                     WHERE site_id = $1 AND origin_site = $2 AND message_id = $3",
                    &[&self.site_id(), &origin_site, &origin_message_id],
                )
                .await?
                .get(0);
            let orig_env: Envelope =
                serde_json::from_value(orig_env_json).map_err(anyhow::Error::from)?;

            let (result_to, result_cc) =
                orig_env.reply_all_recipients(&conv_addr, parent_service.as_ref());

            // Check if this is the local Studio path (sender is a local human on this site).
            // Section 5: "On the local Studio path, the result references the final message already
            // displayed rather than adding a duplicate answer."
            let is_local_studio_sender = if orig_env.from.site == self.site_id() {
                tx.query_opt(
                    "SELECT kind FROM fed_correspondents WHERE site_id = $1 AND address = $2",
                    &[&self.site_id(), &orig_env.from.as_canonical()],
                )
                .await?
                .is_some_and(|r| r.get::<_, &str>(0) == CorrespondentKind::Human.as_str())
            } else {
                false
            };

            let res_msg_id = Uuid::new_v4().to_string();
            let mut refs = orig_env.references.clone();
            if !refs.contains(&orig_env.message_id) {
                refs.push(orig_env.message_id.clone());
            }
            let result_text = if turn_kind == "compact" {
                final_text.to_owned()
            } else if is_local_studio_sender {
                summary
                    .unwrap_or("Turn finished; see referenced canonical message.")
                    .to_owned()
            } else {
                final_text.to_owned()
            };

            let metadata = if turn_kind == "compact" {
                let mut meta = serde_json::Map::new();
                if let Some(cid) = compaction_id {
                    meta.insert("compaction_id".into(), json!(cid));
                }
                if let Some(tseq) = compact_through_seq {
                    meta.insert("through_seq".into(), json!(tseq));
                }
                if let Some(s) = summary {
                    meta.insert("summary".into(), json!(s));
                }
                if meta.is_empty() {
                    None
                } else {
                    Some(Value::Object(meta))
                }
            } else {
                summary.map(|s| json!({ "summary": s }))
            };

            let result_envelope = Envelope {
                version: ENVELOPE_VERSION,
                origin_site: self.site_id().to_owned(),
                message_id: res_msg_id.clone(),
                from: conv_addr.clone(),
                to: result_to.clone(),
                cc: result_cc.clone(),
                in_reply_to: Some(orig_env.message_id.clone()),
                references: refs,
                issued_at: Utc::now(),
                expires_at: None,
                kind: MessageKind::Result,
                payload: Payload {
                    text: result_text,
                    model: None,
                    harness: Some(harness.to_owned()),
                    outcome: Some(outcome),
                    turn_id: Some(turn_id),
                    request_message_id: Some(orig_env.message_id.clone()),
                    canonical_message_id: final_message_id,
                    metadata,
                },
                attachments: manifests,
            };
            let signed_result = self
                .identity
                .sign_envelope(result_envelope)
                .map_err(FedError::Internal)?;

            // Persist the Result envelope.
            let res_env_json =
                serde_json::to_value(&signed_result.envelope).map_err(anyhow::Error::from)?;
            tx.execute(
                "INSERT INTO fed_envelopes
                    (site_id, origin_site, message_id, content_hash, envelope_json, signature_b64,
                     from_address, kind, in_reply_to, issued_at, expires_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 'result', $8, $9, NULL)",
                &[
                    &self.site_id(),
                    &signed_result.envelope.origin_site,
                    &signed_result.envelope.message_id,
                    &signed_result.content_hash,
                    &res_env_json,
                    &signed_result.signature_b64,
                    &signed_result.envelope.from.as_canonical(),
                    &signed_result.envelope.in_reply_to,
                    &signed_result.envelope.issued_at,
                ],
            )
            .await?;

            // Deliver result to each recipient (local direct or durable remote outbox) atomically!
            let mut seen = BTreeSet::new();
            let mut targets: Vec<(Address, &'static str)> = Vec::new();
            for addr in &result_to {
                if seen.insert(addr.clone()) {
                    targets.push((addr.clone(), "to"));
                }
            }
            for addr in &result_cc {
                if seen.insert(addr.clone()) {
                    targets.push((addr.clone(), "cc"));
                }
            }
            for (recipient, role) in targets {
                let delivery_id = Uuid::new_v4();
                let recip_str = recipient.as_canonical();
                let initial_status = if recipient.site == self.site_id() {
                    "delivering_local"
                } else {
                    "pending_delivery"
                };
                tx.execute(
                    "INSERT INTO fed_origin_deliveries
                        (id, site_id, message_id, recipient_address, recipient_site, role, status)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                    &[
                        &delivery_id,
                        &self.site_id(),
                        &res_msg_id,
                        &recip_str,
                        &recipient.site,
                        &role,
                        &initial_status,
                    ],
                )
                .await?;

                if recipient.site == self.site_id() {
                    if let Ok(receipt) = self
                        .record_delivery_tx(tx, &signed_result, &recipient, role, verified_atts)
                        .await
                    {
                        Self::apply_receipt_to_origin_delivery_tx(
                            tx,
                            self.site_id(),
                            &res_msg_id,
                            &recip_str,
                            &receipt,
                        )
                        .await?;
                    }
                } else {
                    let outbox_id = Uuid::new_v4();
                    let inbox_payload = PeerInboxPayload {
                        signed_envelope: signed_result.clone(),
                        target_recipient: recipient.clone(),
                        delivery_role: role.to_owned(),
                        attachments: raw_uploads.to_vec(),
                    };
                    let payload_json =
                        serde_json::to_value(&inbox_payload).map_err(anyhow::Error::from)?;
                    tx.execute(
                        "INSERT INTO fed_outbox
                            (id, site_id, kind, target_site, target_recipient, message_id, payload_json)
                         VALUES ($1, $2, 'envelope', $3, $4, $5, $6)",
                        &[
                            &outbox_id,
                            &self.site_id(),
                            &recipient.site,
                            &recip_str,
                            &res_msg_id,
                            &payload_json,
                        ],
                    )
                    .await?;
                    remote_enqueued = true;
                }
            }
            result_message_id = Some(res_msg_id);
        }

        // 3. Mark attempt & turn terminal BEFORE queueing any next/auto-compact turn so
        //    `fed_turns_one_active_per_conv` stays satisfied.
        let outcome_str = outcome.as_str();
        if let Some(att_id) = attempt_id {
            tx.execute(
                "UPDATE fed_turn_attempts
                 SET status = $2, finished_at = now()
                 WHERE id = $1",
                &[&att_id, &outcome_str],
            )
            .await?;
        }

        let summary_text = summary.unwrap_or(final_text);
        tx.execute(
            "UPDATE fed_turns
             SET status = $2,
                 outcome_summary = $3,
                 final_message_id = $4,
                 result_message_id = $5,
                 finished_at = now(),
                 updated_at = now()
             WHERE id = $1",
            &[
                &turn_id,
                &outcome_str,
                &summary_text,
                &final_message_id,
                &result_message_id,
            ],
        )
        .await?;

        let finish_seq: i64 = tx
            .query_one(
                "INSERT INTO fed_turn_events
                    (site_id, conversation_address, turn_id, attempt_id, kind, payload)
                 VALUES ($1, $2, $3, $4, 'turn_finished', $5)
                 RETURNING seq",
                &[
                    &self.site_id(),
                    &conv_addr_str,
                    &turn_id,
                    &event_attempt,
                    &json!({
                        "outcome": outcome,
                        "final_message_id": final_message_id,
                        "result_message_id": result_message_id,
                        "compaction_id": compaction_id,
                    }),
                ],
            )
            .await?
            .get(0);

        // 4. Advance the queue (or queue an auto-compaction turn before admitting waiting work).
        let mut next_admitted = None;
        let mut pushed_receipt = false;
        let mut auto_queued = false;
        if turn_kind == "normal"
            && outcome == TurnOutcome::Completed
            && (self.config.auto_compact_max_turns.is_some()
                || self.config.auto_compact_max_chars.is_some())
        {
            let last_through: i64 = tx
                .query_opt(
                    "SELECT through_seq FROM fed_compactions
                     WHERE site_id = $1 AND conversation_address = $2
                     ORDER BY seq DESC LIMIT 1",
                    &[&self.site_id(), &conv_addr_str],
                )
                .await?
                .map(|r| r.get(0))
                .unwrap_or(0);

            let stats = tx
                .query_one(
                    "SELECT COALESCE(COUNT(DISTINCT turn_id) FILTER (WHERE role = 'assistant'), 0)::bigint,
                            COALESCE(SUM(char_length(content)), 0)::bigint,
                            COALESCE(MAX(seq), 0)::bigint
                     FROM fed_canonical_history
                     WHERE site_id = $1 AND conversation_address = $2 AND seq > $3",
                    &[&self.site_id(), &conv_addr_str, &last_through],
                )
                .await?;
            let uncompacted_turns: i64 = stats.get(0);
            let uncompacted_chars: i64 = stats.get(1);
            let max_seq: i64 = stats.get(2);

            let over_turns = self
                .config
                .auto_compact_max_turns
                .is_some_and(|limit| uncompacted_turns >= limit as i64);
            let over_chars = self
                .config
                .auto_compact_max_chars
                .is_some_and(|limit| uncompacted_chars >= limit as i64);

            if max_seq > last_through && (over_turns || over_chars) {
                let auto_turn_id = Uuid::new_v4();
                let auto_snapshot = json!({
                    "turn_kind": "compact",
                    "trigger": "auto",
                    "through_seq": max_seq,
                    "instructions": Value::Null,
                    "payload": {
                        "text": "/compact",
                        "harness": harness,
                    },
                });
                tx.execute(
                    "INSERT INTO fed_turns
                        (id, site_id, conversation_address, request_id, origin_site, origin_message_id,
                         input_snapshot, included_delivery_seqs, mailbox_cursor_after, turn_kind, status)
                     VALUES ($1, $2, $3, NULL, $4, $5, $6, '{}', 0, 'compact', 'queued')",
                    &[
                        &auto_turn_id,
                        &self.site_id(),
                        &conv_addr_str,
                        &self.site_id(),
                        &format!("compact-{auto_turn_id}"),
                        &auto_snapshot,
                    ],
                )
                .await?;
                next_admitted = Some(auto_turn_id);
                auto_queued = true;
            }
        }
        if !auto_queued {
            let (next, pushed) = self.try_admit_next_tx(tx, conv_addr_str, true).await?;
            next_admitted = next;
            pushed_receipt = pushed;
        }

        Ok(CommittedOutcome {
            final_message_id,
            result_message_id,
            compaction_id,
            next_admitted_turn_id: next_admitted,
            remote_enqueued: remote_enqueued || pushed_receipt,
            finish_seq,
            compaction_event,
        })
    }

    /// Turn-bound steering (`docs/harness-design.md` Section 5).
    ///
    /// Explicitly targets an existing `turn_id` and is supported ONLY when the active adapter
    /// advertised `supports_steer == true`. If the target turn already ended, returns 409 Conflict
    /// and NEVER steers the next turn!
    pub async fn steer_turn(
        &self,
        actor: &Actor,
        turn_id: Uuid,
        req: SteerTurnRequest,
    ) -> FedResult<TurnSteerDirective> {
        if req.instruction.trim().is_empty() {
            return Err(FedError::BadRequest("Steer instruction cannot be empty".into()));
        }
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        let row = tx
            .query_opt(
                "SELECT t.status, t.current_attempt_id, a.supports_steer
                 FROM fed_turns t
                 LEFT JOIN fed_turn_attempts a ON a.id = t.current_attempt_id
                 WHERE t.site_id = $1 AND t.id = $2
                 FOR UPDATE OF t",
                &[&self.site_id(), &turn_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Turn {turn_id} not found")))?;

        let status: String = row.get(0);
        let attempt_id: Option<Uuid> = row.get(1);
        let supports_steer: Option<bool> = row.get(2);

        if matches!(
            status.as_str(),
            "completed" | "failed" | "cancelled" | "uncertain"
        ) {
            return Err(FedError::conflict(format!(
                "Target turn {turn_id} has already ended ({status}); will not steer a subsequent turn"
            )));
        }
        if status != "running" {
            return Err(FedError::conflict(format!(
                "Target turn {turn_id} is not actively running (status: {status})"
            )));
        }
        let attempt_id = attempt_id
            .ok_or_else(|| FedError::conflict("Target turn has no active attempt"))?;
        if supports_steer != Some(true) {
            return Err(FedError::conflict(
                "Active harness adapter does not support turn-bound steering",
            ));
        }

        let steer_id = Uuid::new_v4();
        let created_at: DateTime<Utc> = tx
            .query_one(
                "INSERT INTO fed_turn_steers
                    (id, site_id, turn_id, attempt_id, instruction, requested_by)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 RETURNING created_at",
                &[
                    &steer_id,
                    &self.site_id(),
                    &turn_id,
                    &attempt_id,
                    &req.instruction,
                    &actor.address.as_canonical(),
                ],
            )
            .await?
            .get(0);

        tx.commit().await?;
        Ok(TurnSteerDirective {
            id: steer_id,
            turn_id,
            attempt_id,
            instruction: req.instruction,
            requested_by: actor.address.as_canonical(),
            created_at,
        })
    }

    /// Request cancellation of an active turn (a request, not proof of termination).
    pub async fn cancel_turn(
        &self,
        _actor: &Actor,
        turn_id: Uuid,
        req: CancelTurnRequest,
    ) -> FedResult<Value> {
        let client = self.db.connect().await?;
        let row = client
            .query_opt(
                "UPDATE fed_turns
                 SET cancel_requested_at = COALESCE(cancel_requested_at, now()),
                     cancel_reason = COALESCE($3, cancel_reason, 'Cancelled by request'),
                     updated_at = now()
                 WHERE site_id = $1 AND id = $2
                 RETURNING status, cancel_requested_at",
                &[&self.site_id(), &turn_id, &req.reason],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Turn {turn_id} not found")))?;
        let status: String = row.get(0);
        let cancel_requested_at: Option<DateTime<Utc>> = row.get(1);
        Ok(json!({
            "turn_id": turn_id,
            "status": status,
            "cancel_requested_at": cancel_requested_at,
            "note": "Cancellation requested; not proof of termination until turn finishes."
        }))
    }

    /// Sweep expired worker leases using PostgreSQL database time:
    /// - Lease expired BEFORE `dispatched_at` was recorded -> safe to requeue (`queued`).
    /// - Lease expired AFTER `dispatched_at` was recorded -> move to `reconciling` (NEVER blindly rerun!).
    pub async fn sweep_expired_leases(&self) -> FedResult<LeaseSweepSummary> {
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;
        let summary = Self::sweep_expired_leases_tx(&tx, self.site_id()).await?;
        tx.commit().await?;
        Ok(summary)
    }

    pub(crate) async fn sweep_expired_leases_tx(
        tx: &tokio_postgres::Transaction<'_>,
        site_id: &str,
    ) -> FedResult<LeaseSweepSummary> {
        // 1. Pre-dispatch expired leases -> requeue safely.
        let pre_rows = tx
            .query(
                "SELECT a.id, a.turn_id
                 FROM fed_turn_attempts a
                 JOIN fed_turns t ON t.id = a.turn_id
                 WHERE a.site_id = $1
                   AND t.current_attempt_id = a.id
                   AND a.status = 'claimed'
                   AND a.dispatched_at IS NULL
                   AND a.lease_expires_at <= now()
                 FOR UPDATE OF a, t",
                &[&site_id],
            )
            .await?;
        let mut requeued = 0u64;
        for row in pre_rows {
            let att_id: Uuid = row.get(0);
            let turn_id: Uuid = row.get(1);
            tx.execute(
                "UPDATE fed_turn_attempts SET status = 'expired_requeued', finished_at = now()
                 WHERE id = $1",
                &[&att_id],
            )
            .await?;
            tx.execute(
                "UPDATE fed_turns
                 SET status = 'queued', current_attempt_id = NULL, updated_at = now()
                 WHERE id = $1",
                &[&turn_id],
            )
            .await?;
            requeued += 1;
        }

        // 2. Post-dispatch expired leases -> move to reconciling (never blindly rerun!).
        let post_rows = tx
            .query(
                "SELECT a.id, a.turn_id
                 FROM fed_turn_attempts a
                 JOIN fed_turns t ON t.id = a.turn_id
                 WHERE a.site_id = $1
                   AND t.current_attempt_id = a.id
                   AND a.status = 'dispatched'
                   AND a.dispatched_at IS NOT NULL
                   AND a.lease_expires_at <= now()
                 FOR UPDATE OF a, t",
                &[&site_id],
            )
            .await?;
        let mut reconciling = 0u64;
        for row in post_rows {
            let att_id: Uuid = row.get(0);
            let turn_id: Uuid = row.get(1);
            tx.execute(
                "UPDATE fed_turn_attempts SET status = 'expired_reconciling' WHERE id = $1",
                &[&att_id],
            )
            .await?;
            tx.execute(
                "UPDATE fed_turns SET status = 'reconciling', updated_at = now() WHERE id = $1",
                &[&turn_id],
            )
            .await?;
            reconciling += 1;
        }

        Ok(LeaseSweepSummary {
            requeued_before_dispatch: requeued,
            moved_to_reconciling: reconciling,
        })
    }

    /// Restart recovery (`docs/harness-design.md` Section 3):
    /// - Sweeps expired leases (requeue pre-dispatch, reconcile post-dispatch).
    /// - Runs `try_admit_next` on every target that still has eligible waiting requests.
    /// - Never reads or imports legacy `misakas_prompt_submissions`.
    pub async fn recover_on_startup(&self) -> FedResult<(LeaseSweepSummary, usize)> {
        let sweep = self.sweep_expired_leases().await?;
        let client = self.db.connect().await?;
        let targets: Vec<String> = client
            .query(
                "SELECT DISTINCT target_address FROM fed_pending_requests
                 WHERE site_id = $1 AND status = 'waiting'",
                &[&self.site_id()],
            )
            .await?
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        let mut admitted = 0usize;
        for target in targets {
            if self.try_admit_next(&target).await?.is_some() {
                admitted += 1;
            }
        }
        Ok((sweep, admitted))
    }

    /// Snapshot + watermark for reconnect recovery (`docs/harness-design.md` Section 5).
    pub async fn get_conversation_snapshot(
        &self,
        conversation_address: &Address,
        after_watermark: Option<i64>,
    ) -> FedResult<ConversationSnapshot> {
        let client = self.db.connect().await?;
        let conv_str = conversation_address.as_canonical();
        let conv_row = client
            .query_opt(
                "SELECT last_harness, harness_binding
                 FROM fed_correspondents
                 WHERE site_id = $1 AND address = $2",
                &[&self.site_id(), &conv_str],
            )
            .await?
            .ok_or_else(|| {
                FedError::NotFound(format!("Conversation {conv_str} not found"))
            })?;
        let last_harness: Option<String> = conv_row.get(0);
        let harness_binding: Value = conv_row.get(1);
        let bound_worker_id = harness_binding
            .get("bound_worker_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let latest_compaction =
            Self::fetch_latest_compaction_q(&client, self.site_id(), &conv_str).await?;

        let active_row = client
            .query_opt(
                "SELECT id, status FROM fed_turns
                 WHERE site_id = $1 AND conversation_address = $2
                   AND status IN ('queued', 'claimed', 'running', 'reconciling')
                 LIMIT 1",
                &[&self.site_id(), &conv_str],
            )
            .await?;
        let (active_turn_id, active_turn_status) = match active_row {
            Some(r) => (Some(r.get(0)), Some(r.get(1))),
            None => (None, None),
        };

        let hist_rows = client
            .query(
                "SELECT seq, id, turn_id, role, harness, content, artifacts, created_at
                 FROM fed_canonical_history
                 WHERE site_id = $1 AND conversation_address = $2
                 ORDER BY seq ASC",
                &[&self.site_id(), &conv_str],
            )
            .await?;
        let mut canonical_history = Vec::with_capacity(hist_rows.len());
        for row in hist_rows {
            let atts_val: Value = row.get(6);
            canonical_history.push(CanonicalMessage {
                seq: row.get(0),
                id: row.get(1),
                turn_id: row.get(2),
                role: row.get(3),
                harness: row.get(4),
                content: row.get(5),
                artifacts: serde_json::from_value(atts_val).unwrap_or_default(),
                created_at: row.get(7),
            });
        }

        let min_seq = after_watermark.unwrap_or(0);
        let ev_rows = client
            .query(
                "SELECT seq, turn_id, attempt_id, kind, payload, created_at
                 FROM fed_turn_events
                 WHERE site_id = $1 AND conversation_address = $2 AND seq > $3
                 ORDER BY seq ASC",
                &[&self.site_id(), &conv_str, &min_seq],
            )
            .await?;
        let mut watermark = min_seq;
        let mut events = Vec::with_capacity(ev_rows.len());
        for row in ev_rows {
            let seq: i64 = row.get(0);
            if seq > watermark {
                watermark = seq;
            }
            events.push(TurnEventRecord {
                seq,
                turn_id: row.get(1),
                attempt_id: row.get(2),
                kind: row.get(3),
                payload: row.get(4),
                created_at: row.get(5),
            });
        }

        Ok(ConversationSnapshot {
            conversation_address: conversation_address.clone(),
            watermark,
            active_turn_id,
            active_turn_status,
            last_harness,
            bound_worker_id,
            latest_compaction,
            canonical_history,
            events,
        })
    }
}
