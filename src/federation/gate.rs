//! Human stop-control gate (`docs/harness-design.md` Section 4).
//!
//! Ordinary mail proceeds without calling a human or an approval service.
//! A human can:
//! - **Pause a sender** at its home site (holds outbound mail before dispatch; does not unsend
//!   already-dispatched mail or undo a running tool call).
//! - **Hold a particular message** before dispatch (outbound) or before admission (inbound).
//!
//! The site owns the hold; a bridge presents it and submits an authenticated human decision
//! bound to the exact `(revision, content_hash, recipients_hash, attachments_hash)`.
//! Changing the content invalidates any prior release. A bridge outage leaves held mail held
//! and ordinary mail flowing.

use crate::federation::FederationEngine;
use crate::federation::mail::{PeerInboxPayload, VerifiedAttachment};
use crate::federation::types::{
    Actor, Address, AttachmentUpload, Envelope, FedError, FedResult, SignedEnvelope,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::str::FromStr;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldRecord {
    pub id: Uuid,
    pub direction: String,
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_delivery_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_request_id: Option<Uuid>,
    pub target_address: Address,
    pub revision: i32,
    pub content_hash: String,
    pub recipients_hash: String,
    pub attachments_hash: String,
    pub reason: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldDecisionAction {
    Release,
    Reject,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldDecisionRequest {
    pub action: HoldDecisionAction,
    pub revision: i32,
    pub content_hash: String,
    pub recipients_hash: String,
    pub attachments_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldDecisionResponse {
    pub hold: HoldRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admitted_turn_id: Option<Uuid>,
    pub dispatched_remote: bool,
}

impl FederationEngine {
    /// Pause or resume an outbound sender at its home site.
    pub async fn set_sender_paused(
        &self,
        human: &Actor,
        sender_address: &Address,
        paused: bool,
        reason: &str,
    ) -> FedResult<()> {
        if !human.is_human {
            return Err(FedError::Forbidden(
                "Only an authenticated human may pause or resume a sender".into(),
            ));
        }
        if sender_address.site != self.site_id() {
            return Err(FedError::BadRequest(
                "A sender can only be paused at its home site".into(),
            ));
        }
        let client = self.db.connect().await?;
        client
            .execute(
                "INSERT INTO fed_sender_pauses (site_id, sender_address, paused, reason, updated_by)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (site_id, sender_address) DO UPDATE SET
                    paused = EXCLUDED.paused,
                    reason = EXCLUDED.reason,
                    updated_by = EXCLUDED.updated_by,
                    updated_at = now()",
                &[
                    &self.site_id(),
                    &sender_address.as_canonical(),
                    &paused,
                    &reason,
                    &human.address.as_canonical(),
                ],
            )
            .await?;
        Ok(())
    }

    /// Enable or disable inbound holds on a local service or conversation.
    pub async fn set_inbound_hold_policy(
        &self,
        human: &Actor,
        target: &Address,
        hold_inbound: bool,
    ) -> FedResult<()> {
        if !human.is_human {
            return Err(FedError::Forbidden(
                "Only an authenticated human may update inbound hold policy".into(),
            ));
        }
        let client = self.db.connect().await?;
        let updated = client
            .execute(
                "UPDATE fed_correspondents SET hold_inbound = $3, updated_at = now()
                 WHERE site_id = $1 AND address = $2",
                &[&self.site_id(), &target.as_canonical(), &hold_inbound],
            )
            .await?;
        if updated == 0 {
            return Err(FedError::NotFound(format!(
                "Correspondent {} not found",
                target
            )));
        }
        Ok(())
    }

    /// Place a manual inbound hold on an already-delivered waiting request before admission.
    pub async fn hold_waiting_request(
        &self,
        human: &Actor,
        request_id: Uuid,
        reason: &str,
    ) -> FedResult<HoldRecord> {
        if !human.is_human {
            return Err(FedError::Forbidden(
                "Only an authenticated human may place a hold".into(),
            ));
        }
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;
        let row = tx
            .query_opt(
                "SELECT status, message_id, target_address, current_revision,
                        effective_content_hash, recipients_hash, effective_attachments_hash
                 FROM fed_pending_requests
                 WHERE site_id = $1 AND id = $2
                 FOR UPDATE",
                &[&self.site_id(), &request_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Pending request {request_id} not found")))?;

        let status: String = row.get(0);
        if status != "waiting" {
            return Err(FedError::conflict(format!(
                "Cannot place hold on request in status '{status}'"
            )));
        }
        let message_id: String = row.get(1);
        let target_address: String = row.get(2);
        let revision: i32 = row.get(3);
        let content_hash: String = row.get(4);
        let recipients_hash: String = row.get(5);
        let attachments_hash: String = row.get(6);

        tx.execute(
            "UPDATE fed_pending_requests SET status = 'held', updated_at = now() WHERE id = $1",
            &[&request_id],
        )
        .await?;

        let hold_id = Uuid::new_v4();
        let created_at: DateTime<Utc> = tx
            .query_one(
                "INSERT INTO fed_holds
                    (id, site_id, direction, message_id, pending_request_id, target_address,
                     revision, content_hash, recipients_hash, attachments_hash, reason, status)
                 VALUES ($1, $2, 'inbound', $3, $4, $5, $6, $7, $8, $9, $10, 'pending')
                 RETURNING created_at",
                &[
                    &hold_id,
                    &self.site_id(),
                    &message_id,
                    &request_id,
                    &target_address,
                    &revision,
                    &content_hash,
                    &recipients_hash,
                    &attachments_hash,
                    &reason,
                ],
            )
            .await?
            .get(0);

        tx.commit().await?;
        Ok(HoldRecord {
            id: hold_id,
            direction: "inbound".into(),
            message_id,
            origin_delivery_id: None,
            pending_request_id: Some(request_id),
            target_address: Address::from_str(&target_address)?,
            revision,
            content_hash,
            recipients_hash,
            attachments_hash,
            reason: reason.to_owned(),
            status: "pending".into(),
            decided_by: None,
            decided_at: None,
            created_at,
        })
    }

    /// List holds owned by this site (used by a human UI or approval bridge).
    pub async fn list_holds(&self, status_filter: Option<&str>) -> FedResult<Vec<HoldRecord>> {
        let client = self.db.connect().await?;
        let rows = if let Some(status) = status_filter {
            client
                .query(
                    "SELECT id, direction, message_id, origin_delivery_id, pending_request_id,
                            target_address, revision, content_hash, recipients_hash, attachments_hash,
                            reason, status, decided_by, decided_at, created_at
                     FROM fed_holds
                     WHERE site_id = $1 AND status = $2
                     ORDER BY created_at ASC",
                    &[&self.site_id(), &status],
                )
                .await?
        } else {
            client
                .query(
                    "SELECT id, direction, message_id, origin_delivery_id, pending_request_id,
                            target_address, revision, content_hash, recipients_hash, attachments_hash,
                            reason, status, decided_by, decided_at, created_at
                     FROM fed_holds
                     WHERE site_id = $1
                     ORDER BY created_at ASC",
                    &[&self.site_id()],
                )
                .await?
        };
        let mut holds = Vec::with_capacity(rows.len());
        for row in rows {
            holds.push(HoldRecord {
                id: row.get(0),
                direction: row.get(1),
                message_id: row.get(2),
                origin_delivery_id: row.get(3),
                pending_request_id: row.get(4),
                target_address: Address::from_str(row.get::<_, &str>(5))?,
                revision: row.get(6),
                content_hash: row.get(7),
                recipients_hash: row.get(8),
                attachments_hash: row.get(9),
                reason: row.get(10),
                status: row.get(11),
                decided_by: row.get(12),
                decided_at: row.get(13),
                created_at: row.get(14),
            });
        }
        Ok(holds)
    }

    /// Submit an authenticated human decision on a hold, strictly bound to exact
    /// `(revision, content_hash, recipients_hash, attachments_hash)`.
    ///
    /// - Releasing outbound mail means *may send* (dispatches locally or enqueues outbox).
    /// - Releasing inbound mail means *may admit* (sets waiting and invokes `try_admit_next`).
    pub async fn decide_hold(
        &self,
        human: &Actor,
        hold_id: Uuid,
        decision: HoldDecisionRequest,
    ) -> FedResult<HoldDecisionResponse> {
        if !human.is_human {
            return Err(FedError::Forbidden(
                "Only an authenticated human may decide a hold".into(),
            ));
        }
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        let row = tx
            .query_opt(
                "SELECT direction, message_id, origin_delivery_id, pending_request_id,
                        target_address, revision, content_hash, recipients_hash,
                        attachments_hash, reason, status, created_at
                 FROM fed_holds
                 WHERE site_id = $1 AND id = $2
                 FOR UPDATE",
                &[&self.site_id(), &hold_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Hold {hold_id} not found")))?;

        let direction: String = row.get(0);
        let message_id: String = row.get(1);
        let origin_delivery_id: Option<Uuid> = row.get(2);
        let pending_request_id: Option<Uuid> = row.get(3);
        let target_address_str: String = row.get(4);
        let hold_revision: i32 = row.get(5);
        let hold_content_hash: String = row.get(6);
        let hold_recipients_hash: String = row.get(7);
        let hold_attachments_hash: String = row.get(8);
        let reason: String = row.get(9);
        let status: String = row.get(10);
        let created_at: DateTime<Utc> = row.get(11);

        if status != "pending" {
            return Err(FedError::conflict(format!(
                "Hold {hold_id} is no longer pending (status: {status})"
            )));
        }

        // Verify the decision is bound to the exact revision, content, recipients, and attachments!
        if decision.revision != hold_revision
            || decision.content_hash != hold_content_hash
            || decision.recipients_hash != hold_recipients_hash
            || decision.attachments_hash != hold_attachments_hash
        {
            return Err(FedError::conflict(
                "Decision hashes or revision do not match the held content; release rejected",
            ));
        }

        // For inbound holds, double-check that the pending request itself still matches!
        if let Some(req_id) = pending_request_id {
            let pr = tx
                .query_one(
                    "SELECT current_revision, effective_content_hash, recipients_hash,
                            effective_attachments_hash, status
                     FROM fed_pending_requests WHERE id = $1 FOR UPDATE",
                    &[&req_id],
                )
                .await?;
            let pr_rev: i32 = pr.get(0);
            let pr_hash: String = pr.get(1);
            let pr_recip: String = pr.get(2);
            let pr_att: String = pr.get(3);
            let pr_status: String = pr.get(4);
            if pr_status != "held"
                || pr_rev != decision.revision
                || pr_hash != decision.content_hash
                || pr_recip != decision.recipients_hash
                || pr_att != decision.attachments_hash
            {
                return Err(FedError::conflict(
                    "Pending request changed since hold was created; release invalidated",
                ));
            }
        }

        let new_status = match decision.action {
            HoldDecisionAction::Release => "released",
            HoldDecisionAction::Reject => "rejected",
        };
        let decider = human.address.as_canonical();
        let decided_at: DateTime<Utc> = tx
            .query_one(
                "UPDATE fed_holds
                 SET status = $2, decided_by = $3, decided_at = now()
                 WHERE id = $1
                 RETURNING decided_at",
                &[&hold_id, &new_status, &decider],
            )
            .await?
            .get(0);

        let mut admitted_turn_id = None;
        let mut dispatched_remote = false;

        match (direction.as_str(), decision.action) {
            ("inbound", HoldDecisionAction::Release) => {
                if let Some(req_id) = pending_request_id {
                    tx.execute(
                        "UPDATE fed_pending_requests SET status = 'waiting', updated_at = now()
                         WHERE id = $1 AND status = 'held'",
                        &[&req_id],
                    )
                    .await?;
                    // Releasing inbound mail means *may admit*: run the single admission operation.
                    let (admitted, pushed_receipt) = self
                        .try_admit_next_tx(&tx, &target_address_str, true)
                        .await?;
                    admitted_turn_id = admitted;
                    if pushed_receipt {
                        dispatched_remote = true;
                    }
                }
            }
            ("inbound", HoldDecisionAction::Reject) => {
                if let Some(req_id) = pending_request_id {
                    tx.execute(
                        "UPDATE fed_pending_requests SET status = 'rejected', updated_at = now()
                         WHERE id = $1",
                        &[&req_id],
                    )
                    .await?;
                }
            }
            ("outbound", HoldDecisionAction::Release) => {
                if let Some(delivery_id) = origin_delivery_id {
                    let del = tx
                        .query_one(
                            "SELECT recipient_address, recipient_site, role
                             FROM fed_origin_deliveries WHERE id = $1 FOR UPDATE",
                            &[&delivery_id],
                        )
                        .await?;
                    let recip_str: String = del.get(0);
                    let recip_site: String = del.get(1);
                    let role: String = del.get(2);
                    let recip_addr = Address::from_str(&recip_str)?;

                    // Reload immutable signed envelope and verified attachment bytes.
                    let env_row = tx
                        .query_one(
                            "SELECT content_hash, envelope_json, signature_b64
                             FROM fed_envelopes
                             WHERE site_id = $1 AND origin_site = $1 AND message_id = $2",
                            &[&self.site_id(), &message_id],
                        )
                        .await?;
                    let content_hash: String = env_row.get(0);
                    let env_json: Value = env_row.get(1);
                    let signature_b64: String = env_row.get(2);
                    let envelope: Envelope =
                        serde_json::from_value(env_json).map_err(anyhow::Error::from)?;
                    let signed = SignedEnvelope {
                        envelope: envelope.clone(),
                        content_hash,
                        signature_b64,
                    };

                    let mut verified_atts = Vec::new();
                    let mut uploads = Vec::new();
                    for att in &envelope.attachments {
                        let bytes: Vec<u8> = tx
                            .query_one(
                                "SELECT bytes FROM fed_attachments
                                 WHERE site_id = $1 AND sha256 = $2",
                                &[&self.site_id(), &att.sha256],
                            )
                            .await?
                            .get(0);
                        uploads.push(AttachmentUpload {
                            name: att.name.clone(),
                            media_type: att.media_type.clone(),
                            sha256: att.sha256.clone(),
                            content_b64: STANDARD.encode(&bytes),
                        });
                        verified_atts.push(VerifiedAttachment {
                            manifest: att.clone(),
                            bytes,
                        });
                    }

                    if recip_site == self.site_id() {
                        let receipt = self
                            .record_delivery_tx(&tx, &signed, &recip_addr, &role, &verified_atts)
                            .await?;
                        admitted_turn_id = receipt.admitted_turn_id;
                        Self::apply_receipt_to_origin_delivery_tx(
                            &tx,
                            self.site_id(),
                            &message_id,
                            &recip_str,
                            &receipt,
                        )
                        .await?;
                    } else {
                        tx.execute(
                            "UPDATE fed_origin_deliveries
                             SET status = 'pending_delivery', updated_at = now()
                             WHERE id = $1",
                            &[&delivery_id],
                        )
                        .await?;
                        let outbox_id = Uuid::new_v4();
                        let inbox_payload = PeerInboxPayload {
                            signed_envelope: signed,
                            target_recipient: recip_addr,
                            delivery_role: role,
                            attachments: uploads,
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
                                &recip_site,
                                &recip_str,
                                &message_id,
                                &payload_json,
                            ],
                        )
                        .await?;
                        dispatched_remote = true;
                    }
                }
            }
            ("outbound", HoldDecisionAction::Reject) => {
                if let Some(delivery_id) = origin_delivery_id {
                    tx.execute(
                        "UPDATE fed_origin_deliveries
                         SET status = 'rejected', last_error = 'Rejected by human gate', updated_at = now()
                         WHERE id = $1",
                        &[&delivery_id],
                    )
                    .await?;
                }
            }
            _ => {}
        }

        tx.commit().await?;
        if dispatched_remote {
            self.notify_outbox();
        }

        Ok(HoldDecisionResponse {
            hold: HoldRecord {
                id: hold_id,
                direction,
                message_id,
                origin_delivery_id,
                pending_request_id,
                target_address: Address::from_str(&target_address_str)?,
                revision: hold_revision,
                content_hash: hold_content_hash,
                recipients_hash: hold_recipients_hash,
                attachments_hash: hold_attachments_hash,
                reason,
                status: new_status.into(),
                decided_by: Some(decider),
                decided_at: Some(decided_at),
                created_at,
            },
            admitted_turn_id,
            dispatched_remote,
        })
    }
}
