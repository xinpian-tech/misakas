//! Unified message submission, destination delivery, deduplication, admission, edit, withdraw,
//! and out-of-order result correlation (`docs/harness-design.md` Sections 1, 2, 3, 6).

use crate::federation::FederationEngine;
use crate::federation::crypto::{
    SignedReceipt, attachments_hash, canonical_hash, recipients_hash, sha256_hex,
    verify_signed_envelope, verify_signed_receipt,
};
use crate::federation::types::{
    Actor, Address, AttachmentManifest, AttachmentUpload, CorrespondentKind, DeliveryReceipt,
    ENVELOPE_VERSION, Envelope, FedError, FedResult, MessageKind, Payload, SenderState,
    SignedEnvelope, TurnOutcome,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use tokio_postgres::Transaction;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitMessageRequest {
    #[serde(default)]
    pub idempotency_key: Option<String>,
    pub to: Vec<Address>,
    #[serde(default)]
    pub cc: Vec<Address>,
    #[serde(default)]
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
    pub kind: MessageKind,
    pub payload: Payload,
    #[serde(default)]
    pub attachments: Vec<AttachmentUpload>,
    /// Optional explicit human hold before dispatch (for gate workflows / testing).
    #[serde(default)]
    pub hold_outbound: bool,
    #[serde(default)]
    pub hold_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OriginDeliveryStatus {
    pub delivery_id: Uuid,
    pub recipient: Address,
    pub role: String,
    pub state: SenderState,
    pub raw_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_receipt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bound_child_address: Option<Address>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_request_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admitted_turn_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_message_id: Option<String>,
    pub result_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitMessageResponse {
    pub message_id: String,
    pub origin_site: String,
    pub from: Address,
    pub content_hash: String,
    pub deliveries: Vec<OriginDeliveryStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInboxPayload {
    pub signed_envelope: SignedEnvelope,
    pub target_recipient: Address,
    pub delivery_role: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentUpload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditPendingRequestBody {
    pub payload: Payload,
    #[serde(default)]
    pub attachments: Vec<AttachmentUpload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditPendingResponse {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalidated_holds: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WithdrawPendingResponse {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PeerControlAction {
    Edit {
        origin_site: String,
        message_id: String,
        target_address: Address,
        edited_by: Address,
        payload: Payload,
        attachments: Vec<AttachmentUpload>,
    },
    Withdraw {
        origin_site: String,
        message_id: String,
        target_address: Address,
        requested_by: Address,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxEntry {
    pub seq: i64,
    pub receipt_id: Uuid,
    pub origin_site: String,
    pub message_id: String,
    pub from: Address,
    pub delivery_role: String,
    pub kind: MessageKind,
    pub in_reply_to: Option<String>,
    pub bound_child_address: Option<Address>,
    pub payload: Payload,
    pub attachments: Vec<AttachmentManifest>,
    pub received_at: DateTime<Utc>,
}

/// Decoded and verified attachment ready to persist in `fed_attachments`.
pub(crate) struct VerifiedAttachment {
    pub manifest: AttachmentManifest,
    pub bytes: Vec<u8>,
}

pub(crate) fn verify_attachments(
    uploads: &[AttachmentUpload],
    expected_manifests: Option<&[AttachmentManifest]>,
) -> FedResult<Vec<VerifiedAttachment>> {
    let mut verified = Vec::with_capacity(uploads.len());
    let mut by_sha = BTreeMap::new();
    for upload in uploads {
        let bytes = STANDARD
            .decode(upload.content_b64.trim())
            .map_err(|_| FedError::BadRequest(format!("Invalid base64 in attachment {}", upload.name)))?;
        let computed = sha256_hex(&bytes);
        if computed != upload.sha256 {
            return Err(FedError::BadRequest(format!(
                "Attachment {} SHA-256 mismatch: expected {}, got {}",
                upload.name, upload.sha256, computed
            )));
        }
        let manifest = AttachmentManifest {
            name: upload.name.clone(),
            media_type: upload.media_type.clone(),
            size_bytes: bytes.len() as u64,
            sha256: computed.clone(),
        };
        by_sha.insert(computed, (manifest.clone(), bytes.clone()));
        verified.push(VerifiedAttachment { manifest, bytes });
    }
    if let Some(expected) = expected_manifests {
        for exp in expected {
            match by_sha.get(&exp.sha256) {
                None => {
                    return Err(FedError::BadRequest(format!(
                        "Missing attachment bytes for manifest entry {} ({})",
                        exp.name, exp.sha256
                    )));
                }
                Some((actual, _)) => {
                    if actual.size_bytes != exp.size_bytes {
                        return Err(FedError::BadRequest(format!(
                            "Attachment {} size mismatch: expected {}, got {}",
                            exp.name, exp.size_bytes, actual.size_bytes
                        )));
                    }
                }
            }
        }
    }
    Ok(verified)
}

pub(crate) async fn store_attachments_tx(
    tx: &Transaction<'_>,
    site_id: &str,
    attachments: &[VerifiedAttachment],
) -> FedResult<()> {
    for att in attachments {
        let size = i64::try_from(att.manifest.size_bytes)
            .map_err(|_| FedError::BadRequest("Attachment size overflow".into()))?;
        tx.execute(
            "INSERT INTO fed_attachments (site_id, sha256, media_type, size_bytes, bytes)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (site_id, sha256) DO NOTHING",
            &[
                &site_id,
                &att.manifest.sha256,
                &att.manifest.media_type,
                &size,
                &att.bytes,
            ],
        )
        .await?;
    }
    Ok(())
}

impl FederationEngine {
    /// Submit a message from an authenticated local actor (Studio human or agent tool).
    ///
    /// - Derives `from` strictly from `actor.address`.
    /// - Enforces retry-key idempotency (identical intent returns original message; changed intent -> 409).
    /// - Persists envelope, verified attachments, and per-recipient deliveries before any dispatch.
    /// - Applies outbound sender pause / message hold checks.
    /// - Calls local destination directly for local recipients; enqueues durable outbox for remote recipients.
    pub async fn submit_message(
        &self,
        actor: &Actor,
        req: SubmitMessageRequest,
    ) -> FedResult<SubmitMessageResponse> {
        if actor.address.site != self.site_id() {
            return Err(FedError::Forbidden(format!(
                "Actor {} does not belong to site {}",
                actor.address,
                self.site_id()
            )));
        }
        if req.to.is_empty() {
            return Err(FedError::BadRequest("At least one To recipient is required".into()));
        }
        if req.kind == MessageKind::JobRequest && req.to.len() != 1 {
            return Err(FedError::BadRequest(
                "A job_request must have exactly one direct To agent target".into(),
            ));
        }

        let verified_atts = verify_attachments(&req.attachments, None)?;
        let manifests: Vec<AttachmentManifest> =
            verified_atts.iter().map(|a| a.manifest.clone()).collect();

        // Compute deterministic intent hash for idempotency checking (excludes timestamps/random IDs).
        let intent_hash = canonical_hash(&json!({
            "from": actor.address.as_canonical(),
            "to": req.to,
            "cc": req.cc,
            "in_reply_to": req.in_reply_to,
            "references": req.references,
            "expires_at": req.expires_at,
            "kind": req.kind,
            "payload": req.payload,
            "attachments": manifests,
            "hold_outbound": req.hold_outbound,
        }))?;

        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;

        // 1. Check idempotency key if supplied.
        if let Some(key) = req.idempotency_key.as_deref() {
            let key = key.trim();
            if key.is_empty() || key.len() > 128 {
                return Err(FedError::BadRequest("Invalid idempotency_key length".into()));
            }
            if let Some(existing) = tx
                .query_opt(
                    "SELECT intent_hash, message_id FROM fed_idempotency_keys
                     WHERE site_id = $1 AND sender_address = $2 AND idempotency_key = $3",
                    &[&self.site_id(), &actor.address.as_canonical(), &key],
                )
                .await?
            {
                let old_intent: String = existing.get(0);
                let old_msg_id: String = existing.get(1);
                if old_intent != intent_hash {
                    return Err(FedError::conflict(
                        "Idempotency key already used with different intent",
                    ));
                }
                tx.commit().await?;
                return self.get_message_status(&old_msg_id).await;
            }
        }

        // 2. Build & sign versioned V1 JSON envelope.
        let message_id = Uuid::new_v4().to_string();
        let envelope = Envelope {
            version: ENVELOPE_VERSION,
            origin_site: self.site_id().to_owned(),
            message_id: message_id.clone(),
            from: actor.address.clone(),
            to: req.to.clone(),
            cc: req.cc.clone(),
            in_reply_to: req.in_reply_to.clone(),
            references: req.references.clone(),
            issued_at: Utc::now(),
            expires_at: req.expires_at,
            kind: req.kind,
            payload: req.payload.clone(),
            attachments: manifests.clone(),
        };
        let signed = self
            .identity
            .sign_envelope(envelope)
            .map_err(|e| FedError::BadRequest(e.to_string()))?;

        // 3. Persist envelope, attachments, and idempotency key.
        let env_json = serde_json::to_value(&signed.envelope).map_err(anyhow::Error::from)?;
        tx.execute(
            "INSERT INTO fed_envelopes
                (site_id, origin_site, message_id, content_hash, envelope_json, signature_b64,
                 from_address, kind, in_reply_to, issued_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
            &[
                &self.site_id(),
                &signed.envelope.origin_site,
                &signed.envelope.message_id,
                &signed.content_hash,
                &env_json,
                &signed.signature_b64,
                &signed.envelope.from.as_canonical(),
                &signed.envelope.kind.as_str(),
                &signed.envelope.in_reply_to,
                &signed.envelope.issued_at,
                &signed.envelope.expires_at,
            ],
        )
        .await?;

        store_attachments_tx(&tx, self.site_id(), &verified_atts).await?;

        if let Some(key) = req.idempotency_key.as_deref() {
            tx.execute(
                "INSERT INTO fed_idempotency_keys
                    (site_id, sender_address, idempotency_key, intent_hash, message_id)
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &self.site_id(),
                    &actor.address.as_canonical(),
                    &key.trim(),
                    &intent_hash,
                    &message_id,
                ],
            )
            .await?;
        }

        // 4. Check outbound sender pause at home site.
        let sender_paused: Option<String> = tx
            .query_opt(
                "SELECT reason FROM fed_sender_pauses
                 WHERE site_id = $1 AND sender_address = $2 AND paused = true",
                &[&self.site_id(), &actor.address.as_canonical()],
            )
            .await?
            .map(|r| r.get(0));

        let should_hold = req.hold_outbound || sender_paused.is_some();
        let hold_reason = req
            .hold_reason
            .clone()
            .or(sender_paused)
            .unwrap_or_else(|| "Held by outbound stop control".into());

        // Deduplicate recipient targets: direct To wins over Cc if both listed.
        let mut recipients: Vec<(Address, &'static str)> = Vec::new();
        let mut seen = BTreeSet::new();
        for addr in &signed.envelope.to {
            if seen.insert(addr.clone()) {
                recipients.push((addr.clone(), "to"));
            }
        }
        for addr in &signed.envelope.cc {
            if seen.insert(addr.clone()) {
                recipients.push((addr.clone(), "cc"));
            }
        }

        let recip_hash = recipients_hash(&signed.envelope.to, &signed.envelope.cc)?;
        let att_hash = attachments_hash(&signed.envelope.attachments)?;

        // 5. Record per-recipient origin deliveries BEFORE dispatch, and dispatch local or enqueue outbox.
        let mut enqueued_remote = false;
        for (recipient, role) in recipients {
            let delivery_id = Uuid::new_v4();
            let recip_canonical = recipient.as_canonical();

            // Check if this specific recipient is blocked in our local directory.
            let is_blocked: bool = tx
                .query_opt(
                    "SELECT blocked FROM fed_directory_resources
                     WHERE site_id = $1 AND address = $2",
                    &[&self.site_id(), &recip_canonical],
                )
                .await?
                .map(|r| r.get(0))
                .unwrap_or(false);

            if is_blocked {
                tx.execute(
                    "INSERT INTO fed_origin_deliveries
                        (id, site_id, message_id, recipient_address, recipient_site, role, status, last_error)
                     VALUES ($1, $2, $3, $4, $5, $6, 'rejected', 'Recipient is blocked by local policy')",
                    &[
                        &delivery_id,
                        &self.site_id(),
                        &message_id,
                        &recip_canonical,
                        &recipient.site,
                        &role,
                    ],
                )
                .await?;
                continue;
            }

            let initial_status = if should_hold {
                "held_for_decision"
            } else if recipient.site == self.site_id() {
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
                    &message_id,
                    &recip_canonical,
                    &recipient.site,
                    &role,
                    &initial_status,
                ],
            )
            .await?;

            if should_hold {
                let hold_id = Uuid::new_v4();
                tx.execute(
                    "INSERT INTO fed_holds
                        (id, site_id, direction, message_id, origin_delivery_id, target_address,
                         revision, content_hash, recipients_hash, attachments_hash, reason, status)
                     VALUES ($1, $2, 'outbound', $3, $4, $5, 1, $6, $7, $8, $9, 'pending')",
                    &[
                        &hold_id,
                        &self.site_id(),
                        &message_id,
                        &delivery_id,
                        &recip_canonical,
                        &signed.content_hash,
                        &recip_hash,
                        &att_hash,
                        &hold_reason,
                    ],
                )
                .await?;
            } else if recipient.site == self.site_id() {
                // Local recipient: call destination operation directly in the same transaction.
                match self
                    .record_delivery_tx(
                        &tx,
                        &signed,
                        &recipient,
                        role,
                        &verified_atts,
                    )
                    .await
                {
                    Ok(receipt) => {
                        Self::apply_receipt_to_origin_delivery_tx(
                            &tx,
                            self.site_id(),
                            &message_id,
                            &recip_canonical,
                            &receipt,
                        )
                        .await?;
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        tx.execute(
                            "UPDATE fed_origin_deliveries
                             SET status = 'rejected', last_error = $4, updated_at = now()
                             WHERE site_id = $1 AND message_id = $2 AND recipient_address = $3",
                            &[&self.site_id(), &message_id, &recip_canonical, &msg],
                        )
                        .await?;
                    }
                }
            } else {
                // Remote recipient: durable outbox entry.
                let outbox_id = Uuid::new_v4();
                let inbox_payload = PeerInboxPayload {
                    signed_envelope: signed.clone(),
                    target_recipient: recipient.clone(),
                    delivery_role: role.to_owned(),
                    attachments: req.attachments.clone(),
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
                        &recip_canonical,
                        &message_id,
                        &payload_json,
                    ],
                )
                .await?;
                enqueued_remote = true;
            }
        }

        tx.commit().await?;
        if enqueued_remote {
            self.notify_outbox();
        }
        self.get_message_status(&message_id).await
    }

    /// Receive a signed envelope over the peer HTTP inbox (`POST /fed/v1/inbox`).
    ///
    /// Verifies:
    /// 1. Peer is known and not blocked; origin_site matches authenticated peer if asserted.
    /// 2. Ed25519 signature over canonical JSON envelope matches origin site's public key.
    /// 3. Origin site can speak for `From` (`from.site == origin_site`).
    /// 4. Target recipient belongs to this site.
    /// 5. Attachment bytes match the SHA-256 digests in the signed manifest.
    pub async fn receive_peer_envelope(
        &self,
        expected_peer_site: Option<&str>,
        payload: PeerInboxPayload,
    ) -> FedResult<DeliveryReceipt> {
        let origin_site = &payload.signed_envelope.envelope.origin_site;
        if let Some(expected) = expected_peer_site
            && expected != origin_site
        {
            return Err(FedError::Forbidden(format!(
                "Peer site {expected} cannot deliver envelope claiming origin {origin_site}"
            )));
        }
        if payload.target_recipient.site != self.site_id() {
            return Err(FedError::BadRequest(format!(
                "Recipient {} does not belong to site {}",
                payload.target_recipient,
                self.site_id()
            )));
        }
        if !matches!(payload.delivery_role.as_str(), "to" | "cc") {
            return Err(FedError::BadRequest(format!(
                "Invalid delivery role: {}",
                payload.delivery_role
            )));
        }
        // Verify target is actually listed in To or Cc according to delivery_role.
        let listed = if payload.delivery_role == "to" {
            payload
                .signed_envelope
                .envelope
                .to
                .contains(&payload.target_recipient)
        } else {
            payload
                .signed_envelope
                .envelope
                .cc
                .contains(&payload.target_recipient)
        };
        if !listed {
            return Err(FedError::BadRequest(format!(
                "Target {} is not listed in envelope's {} recipients",
                payload.target_recipient, payload.delivery_role
            )));
        }

        // Resolve peer public key (dynamically syncing shared directory if new 101st site).
        let peer = self.resolve_peer_site(origin_site).await.map_err(|_| {
            FedError::Forbidden(format!("Untrusted or unknown origin site: {origin_site}"))
        })?;
        if peer.blocked {
            return Err(FedError::Forbidden(format!(
                "Origin site {origin_site} is blocked"
            )));
        }

        // Verify origin Ed25519 signature + canonical hash + From site authority.
        verify_signed_envelope(&payload.signed_envelope, &peer.public_key_b64)
            .map_err(|e| FedError::Forbidden(format!("Envelope verification failed: {e}")))?;

        // Verify attachment bytes against manifest SHA-256 hashes before use.
        let verified_atts = verify_attachments(
            &payload.attachments,
            Some(&payload.signed_envelope.envelope.attachments),
        )?;

        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;
        let receipt = self
            .record_delivery_tx(
                &tx,
                &payload.signed_envelope,
                &payload.target_recipient,
                &payload.delivery_role,
                &verified_atts,
            )
            .await?;
        tx.commit().await?;
        Ok(receipt)
    }

    /// Core destination delivery operation (shared by local delivery and remote peer inbox).
    ///
    /// Deduplicates by `(site_id, origin_site, message_id, local_recipient)`:
    /// - Same `content_hash` -> returns existing receipt (no second mailbox row, no second turn).
    /// - Different `content_hash` -> HTTP 409 Conflict!
    ///
    /// For a direct (`to`) `job_request`, records a pending request and invokes `try_admit_next`
    /// in the same transaction before acknowledging. `Cc` receipts NEVER enter admission.
    pub(crate) async fn record_delivery_tx(
        &self,
        tx: &Transaction<'_>,
        signed: &SignedEnvelope,
        local_recipient: &Address,
        delivery_role: &str,
        verified_atts: &[VerifiedAttachment],
    ) -> FedResult<DeliveryReceipt> {
        let env = &signed.envelope;
        let recip_canonical = local_recipient.as_canonical();

        // 1. Check deduplication by (site_id, origin_site, message_id, local_recipient).
        if let Some(existing) = tx
            .query_opt(
                "SELECT seq, receipt_id, content_hash, delivery_role, bound_child_address, received_at
                 FROM fed_mailbox_deliveries
                 WHERE site_id = $1 AND origin_site = $2 AND message_id = $3 AND local_recipient = $4",
                &[&self.site_id(), &env.origin_site, &env.message_id, &recip_canonical],
            )
            .await?
        {
            let existing_hash: String = existing.get(2);
            if existing_hash != signed.content_hash {
                return Err(FedError::conflict(
                    "Message ID already delivered with different content",
                ));
            }
            let receipt_id: Uuid = existing.get(1);
            let existing_role: String = existing.get(3);
            let bound_child: Option<String> = existing.get(4);
            let received_at: DateTime<Utc> = existing.get(5);
            return self
                .build_receipt_from_existing_tx(
                    tx,
                    receipt_id,
                    &env.origin_site,
                    &env.message_id,
                    local_recipient,
                    &existing_role,
                    &existing_hash,
                    bound_child,
                    received_at,
                )
                .await;
        }

        // 2. Verify local recipient exists.
        let recip_row = tx
            .query_opt(
                "SELECT kind, hold_inbound FROM fed_correspondents
                 WHERE site_id = $1 AND address = $2
                 FOR UPDATE",
                &[&self.site_id(), &recip_canonical],
            )
            .await?
            .ok_or_else(|| {
                FedError::NotFound(format!("Unknown local recipient: {recip_canonical}"))
            })?;
        let recip_kind = CorrespondentKind::from_str(recip_row.get::<_, &str>(0))?;
        let hold_inbound: bool = recip_row.get(1);

        // 3. Persist envelope and verified attachments on destination.
        let env_json = serde_json::to_value(env).map_err(anyhow::Error::from)?;
        if let Some(existing_env) = tx
            .query_opt(
                "SELECT content_hash FROM fed_envelopes
                 WHERE site_id = $1 AND origin_site = $2 AND message_id = $3",
                &[&self.site_id(), &env.origin_site, &env.message_id],
            )
            .await?
        {
            let old_hash: String = existing_env.get(0);
            if old_hash != signed.content_hash {
                return Err(FedError::conflict(
                    "Envelope ID already exists with different content",
                ));
            }
        } else {
            tx.execute(
                "INSERT INTO fed_envelopes
                    (site_id, origin_site, message_id, content_hash, envelope_json, signature_b64,
                     from_address, kind, in_reply_to, issued_at, expires_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                &[
                    &self.site_id(),
                    &env.origin_site,
                    &env.message_id,
                    &signed.content_hash,
                    &env_json,
                    &signed.signature_b64,
                    &env.from.as_canonical(),
                    &env.kind.as_str(),
                    &env.in_reply_to,
                    &env.issued_at,
                    &env.expires_at,
                ],
            )
            .await?;
        }
        store_attachments_tx(tx, self.site_id(), verified_atts).await?;

        // 4. Record mailbox delivery (receipt). Misakas NEVER marks mail read.
        let receipt_id = Uuid::new_v4();
        let delivery_row = tx
            .query_one(
                "INSERT INTO fed_mailbox_deliveries
                    (receipt_id, site_id, origin_site, message_id, local_recipient,
                     delivery_role, content_hash, from_address, kind, in_reply_to)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                 RETURNING seq, received_at",
                &[
                    &receipt_id,
                    &self.site_id(),
                    &env.origin_site,
                    &env.message_id,
                    &recip_canonical,
                    &delivery_role,
                    &signed.content_hash,
                    &env.from.as_canonical(),
                    &env.kind.as_str(),
                    &env.in_reply_to,
                ],
            )
            .await?;
        let delivery_seq: i64 = delivery_row.get(0);
        let received_at: DateTime<Utc> = delivery_row.get(1);

        // 5. Handle direct JobRequest admission (Cc receipts NEVER enter admission!).
        if delivery_role == "to" && env.kind == MessageKind::JobRequest {
            if recip_kind == CorrespondentKind::Human {
                return Err(FedError::BadRequest(format!(
                    "Cannot submit job_request directly to human mailbox {recip_canonical}"
                )));
            }
            let request_id = Uuid::new_v4();
            let payload_json = serde_json::to_value(&env.payload).map_err(anyhow::Error::from)?;
            let atts_json = serde_json::to_value(&env.attachments).map_err(anyhow::Error::from)?;
            let eff_att_hash = attachments_hash(&env.attachments)?;
            let recip_hash = recipients_hash(&env.to, &env.cc)?;
            let conv_addr: Option<String> = if recip_kind == CorrespondentKind::Conversation {
                Some(recip_canonical.clone())
            } else {
                None
            };
            let req_status = if hold_inbound { "held" } else { "waiting" };

            tx.execute(
                "INSERT INTO fed_pending_requests
                    (id, site_id, delivery_seq, origin_site, message_id, target_address,
                     conversation_address, current_revision, effective_payload, effective_attachments,
                     effective_content_hash, effective_attachments_hash, recipients_hash,
                     status, expires_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $9, $10, $11, $12, $13, $14)",
                &[
                    &request_id,
                    &self.site_id(),
                    &delivery_seq,
                    &env.origin_site,
                    &env.message_id,
                    &recip_canonical,
                    &conv_addr,
                    &payload_json,
                    &atts_json,
                    &signed.content_hash,
                    &eff_att_hash,
                    &recip_hash,
                    &req_status,
                    &env.expires_at,
                ],
            )
            .await?;

            // Record immutable revision 1.
            let rev_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO fed_request_revisions
                    (id, request_id, revision, payload_json, attachments_json,
                     content_hash, attachments_hash, edited_by)
                 VALUES ($1, $2, 1, $3, $4, $5, $6, $7)",
                &[
                    &rev_id,
                    &request_id,
                    &payload_json,
                    &atts_json,
                    &signed.content_hash,
                    &eff_att_hash,
                    &env.from.as_canonical(),
                ],
            )
            .await?;

            let mut hold_id_out = None;
            if hold_inbound {
                let hold_id = Uuid::new_v4();
                tx.execute(
                    "INSERT INTO fed_holds
                        (id, site_id, direction, message_id, pending_request_id, target_address,
                         revision, content_hash, recipients_hash, attachments_hash, reason, status)
                     VALUES ($1, $2, 'inbound', $3, $4, $5, 1, $6, $7, $8, $9, 'pending')",
                    &[
                        &hold_id,
                        &self.site_id(),
                        &env.message_id,
                        &request_id,
                        &recip_canonical,
                        &signed.content_hash,
                        &recip_hash,
                        &eff_att_hash,
                        &"Inbound hold enabled on target resource",
                    ],
                )
                .await?;
                hold_id_out = Some(hold_id);
            } else {
                // Attempt immediate admission inside the same transaction before acknowledging!
                // Receipt is returned synchronously to the caller, so no async receipt push needed.
                self.try_admit_next_tx(tx, &recip_canonical, false).await?;
            }

            // Re-read post-admission state of this pending request for the receipt.
            let row = tx
                .query_one(
                    "SELECT status, conversation_address, admitted_turn_id
                     FROM fed_pending_requests WHERE id = $1",
                    &[&request_id],
                )
                .await?;
            let status: String = row.get(0);
            let conv_out: Option<String> = row.get(1);
            let turn_id: Option<Uuid> = row.get(2);
            let bound_child = if recip_kind == CorrespondentKind::Service {
                conv_out.as_deref().map(Address::from_str).transpose()?
            } else {
                None
            };
            return Ok(DeliveryReceipt {
                receipt_id,
                origin_site: env.origin_site.clone(),
                message_id: env.message_id.clone(),
                local_recipient: local_recipient.clone(),
                delivery_role: delivery_role.to_owned(),
                content_hash: signed.content_hash.clone(),
                status,
                pending_request_id: Some(request_id),
                bound_child_address: bound_child,
                admitted_turn_id: turn_id,
                hold_id: hold_id_out,
                received_at,
            });
        }

        // 6. Handle Result correlation on origin when delivered directly (`to`).
        if env.kind == MessageKind::Result && delivery_role == "to" {
            self.correlate_result_tx(tx, env).await?;
        }

        Ok(DeliveryReceipt {
            receipt_id,
            origin_site: env.origin_site.clone(),
            message_id: env.message_id.clone(),
            local_recipient: local_recipient.clone(),
            delivery_role: delivery_role.to_owned(),
            content_hash: signed.content_hash.clone(),
            status: "delivered".into(),
            pending_request_id: None,
            bound_child_address: None,
            admitted_turn_id: None,
            hold_id: None,
            received_at,
        })
    }

    /// Reconstruct a receipt on duplicate delivery of `(origin_site, message_id, local_recipient)`.
    #[allow(clippy::too_many_arguments)]
    async fn build_receipt_from_existing_tx(
        &self,
        tx: &Transaction<'_>,
        receipt_id: Uuid,
        origin_site: &str,
        message_id: &str,
        local_recipient: &Address,
        delivery_role: &str,
        content_hash: &str,
        bound_child: Option<String>,
        received_at: DateTime<Utc>,
    ) -> FedResult<DeliveryReceipt> {
        let req_row = tx
            .query_opt(
                "SELECT id, status, conversation_address, admitted_turn_id
                 FROM fed_pending_requests
                 WHERE site_id = $1 AND origin_site = $2 AND message_id = $3 AND target_address = $4",
                &[
                    &self.site_id(),
                    &origin_site,
                    &message_id,
                    &local_recipient.as_canonical(),
                ],
            )
            .await?;

        if let Some(row) = req_row {
            let request_id: Uuid = row.get(0);
            let status: String = row.get(1);
            let conv: Option<String> = row.get(2);
            let admitted_turn_id: Option<Uuid> = row.get(3);
            let hold_id: Option<Uuid> = tx
                .query_opt(
                    "SELECT id FROM fed_holds
                     WHERE site_id = $1 AND pending_request_id = $2 AND status = 'pending'
                     ORDER BY created_at DESC LIMIT 1",
                    &[&self.site_id(), &request_id],
                )
                .await?
                .map(|r| r.get(0));
            let child_addr = bound_child
                .or_else(|| {
                    conv.filter(|c| c != &local_recipient.as_canonical())
                })
                .as_deref()
                .map(Address::from_str)
                .transpose()?;
            return Ok(DeliveryReceipt {
                receipt_id,
                origin_site: origin_site.to_owned(),
                message_id: message_id.to_owned(),
                local_recipient: local_recipient.clone(),
                delivery_role: delivery_role.to_owned(),
                content_hash: content_hash.to_owned(),
                status,
                pending_request_id: Some(request_id),
                bound_child_address: child_addr,
                admitted_turn_id,
                hold_id,
                received_at,
            });
        }

        Ok(DeliveryReceipt {
            receipt_id,
            origin_site: origin_site.to_owned(),
            message_id: message_id.to_owned(),
            local_recipient: local_recipient.clone(),
            delivery_role: delivery_role.to_owned(),
            content_hash: content_hash.to_owned(),
            status: "delivered".into(),
            pending_request_id: None,
            bound_child_address: bound_child
                .as_deref()
                .map(Address::from_str)
                .transpose()?,
            admitted_turn_id: None,
            hold_id: None,
            received_at,
        })
    }

    /// **THE ONE ADMISSION OPERATION** (`docs/harness-design.md` Section 3).
    ///
    /// Called on:
    /// 1. Direct job_request delivery
    /// 2. Inbound gate release
    /// 3. Turn completion
    /// 4. Server restart recovery
    ///
    /// Under the destination's database lock, selects the oldest eligible waiting request,
    /// rechecks holds, expiry, and effective revision, snapshots unincluded mailbox
    /// correspondence (excluding the admitted request itself), and commits the pinned input
    /// and queued turn atomically — ONLY if the conversation has no active turn.
    pub async fn try_admit_next(&self, target_address: &str) -> FedResult<Option<Uuid>> {
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;
        let (admitted, pushed_receipt) = self.try_admit_next_tx(&tx, target_address, true).await?;
        tx.commit().await?;
        if pushed_receipt {
            self.notify_outbox();
        }
        Ok(admitted)
    }

    /// Returns `(admitted_turn_id, enqueued_remote_receipt)`.
    /// When `push_deferred_receipt` is true (gate release, turn completion, restart recovery)
    /// and the admitted request originated from a remote site, atomically enqueues a signed
    /// updated receipt in `fed_outbox` so the origin learns `bound_child_address` & `admitted_turn_id`.
    pub(crate) async fn try_admit_next_tx(
        &self,
        tx: &Transaction<'_>,
        target_address: &str,
        push_deferred_receipt: bool,
    ) -> FedResult<(Option<Uuid>, bool)> {
        let Some(target_row) = tx
            .query_opt(
                "SELECT kind, next_child_seq, mailbox_cursor, description
                 FROM fed_correspondents
                 WHERE site_id = $1 AND address = $2
                 FOR UPDATE",
                &[&self.site_id(), &target_address],
            )
            .await?
        else {
            return Ok((None, false));
        };
        let target_kind = CorrespondentKind::from_str(target_row.get::<_, &str>(0))?;
        let next_child_seq: i64 = target_row.get(1);
        let conv_cursor: i64 = target_row.get(2);

        // Expire any waiting requests whose expiry timestamp has passed.
        tx.execute(
            "UPDATE fed_pending_requests
             SET status = 'expired', updated_at = now()
             WHERE site_id = $1 AND target_address = $2 AND status = 'waiting'
               AND expires_at IS NOT NULL AND expires_at <= now()",
            &[&self.site_id(), &target_address],
        )
        .await?;

        if target_kind == CorrespondentKind::Conversation {
            // Check whether the conversation already has an active turn.
            let active_exists: bool = tx
                .query_one(
                    "SELECT EXISTS (
                        SELECT 1 FROM fed_turns
                        WHERE site_id = $1 AND conversation_address = $2
                          AND status IN ('queued', 'claimed', 'running', 'reconciling')
                    )",
                    &[&self.site_id(), &target_address],
                )
                .await?
                .get(0);
            if active_exists {
                return Ok((None, false));
            }
        }

        // Select the oldest eligible waiting request with no pending inbound hold.
        let Some(req_row) = tx
            .query_opt(
                "SELECT pr.id, pr.delivery_seq, pr.origin_site, pr.message_id,
                        pr.current_revision, pr.effective_payload, pr.effective_attachments,
                        pr.effective_content_hash, md.from_address,
                        md.receipt_id, md.delivery_role, md.content_hash, md.received_at
                 FROM fed_pending_requests pr
                 JOIN fed_mailbox_deliveries md ON md.seq = pr.delivery_seq
                 WHERE pr.site_id = $1
                   AND pr.target_address = $2
                   AND pr.status = 'waiting'
                   AND (pr.expires_at IS NULL OR pr.expires_at > now())
                   AND NOT EXISTS (
                       SELECT 1 FROM fed_holds h
                       WHERE h.site_id = pr.site_id
                         AND h.pending_request_id = pr.id
                         AND h.status = 'pending'
                   )
                 ORDER BY pr.created_at ASC, pr.delivery_seq ASC
                 LIMIT 1
                 FOR UPDATE OF pr",
                &[&self.site_id(), &target_address],
            )
            .await?
        else {
            return Ok((None, false));
        };

        let request_id: Uuid = req_row.get(0);
        let delivery_seq: i64 = req_row.get(1);
        let origin_site: String = req_row.get(2);
        let origin_message_id: String = req_row.get(3);
        let current_revision: i32 = req_row.get(4);
        let effective_payload: Value = req_row.get(5);
        let effective_attachments: Value = req_row.get(6);
        let effective_content_hash: String = req_row.get(7);
        let from_address: String = req_row.get(8);
        let md_receipt_id: Uuid = req_row.get(9);
        let md_delivery_role: String = req_row.get(10);
        let md_content_hash: String = req_row.get(11);
        let md_received_at: DateTime<Utc> = req_row.get(12);

        // Determine the conversation that will execute this turn.
        // For a service address (`review@B`), first admission atomically creates and binds a child
        // conversation (`review-<seq>@B`) and links the receipt to that child.
        let (conversation_address, mailbox_cursor) = if target_kind == CorrespondentKind::Service {
            let service_addr = Address::from_str(target_address)?;
            let new_seq = next_child_seq + 1;
            let child_addr =
                Address::new(format!("{}-{}", service_addr.local, new_seq), service_addr.site)?;
            let child_canonical = child_addr.as_canonical();
            let child_id = Uuid::new_v4();

            tx.execute(
                "UPDATE fed_correspondents SET next_child_seq = $3, updated_at = now()
                 WHERE site_id = $1 AND address = $2",
                &[&self.site_id(), &target_address, &new_seq],
            )
            .await?;

            tx.execute(
                "INSERT INTO fed_correspondents
                    (id, site_id, address, kind, description, parent_service_address, published)
                 VALUES ($1, $2, $3, 'conversation', $4, $5, false)",
                &[
                    &child_id,
                    &self.site_id(),
                    &child_canonical,
                    &format!("Child conversation for {target_address}"),
                    &target_address,
                ],
            )
            .await?;

            // Bind receipt and pending request to the child conversation atomically.
            tx.execute(
                "UPDATE fed_mailbox_deliveries SET bound_child_address = $2 WHERE seq = $1",
                &[&delivery_seq, &child_canonical],
            )
            .await?;

            (child_canonical, 0i64)
        } else {
            (target_address.to_owned(), conv_cursor)
        };

        // Collect new unincluded mailbox correspondence after the conversation's cursor,
        // STRICTLY EXCLUDING `delivery_seq` (do not include the admitted request twice!).
        let corr_rows = tx
            .query(
                "SELECT md.seq, md.receipt_id, md.origin_site, md.message_id, md.from_address,
                        md.delivery_role, md.kind, md.in_reply_to, e.envelope_json, md.received_at
                 FROM fed_mailbox_deliveries md
                 JOIN fed_envelopes e
                   ON e.site_id = md.site_id
                  AND e.origin_site = md.origin_site
                  AND e.message_id = md.message_id
                 WHERE md.site_id = $1
                   AND md.local_recipient = $2
                   AND md.seq > $3
                   AND md.seq <> $4
                 ORDER BY md.seq ASC",
                &[
                    &self.site_id(),
                    &conversation_address,
                    &mailbox_cursor,
                    &delivery_seq,
                ],
            )
            .await?;

        let mut included_seqs = Vec::with_capacity(corr_rows.len());
        let mut correspondence = Vec::with_capacity(corr_rows.len());
        let mut cursor_after = mailbox_cursor;
        for row in corr_rows {
            let seq: i64 = row.get(0);
            let receipt_id: Uuid = row.get(1);
            let c_origin: String = row.get(2);
            let c_msg_id: String = row.get(3);
            let c_from: String = row.get(4);
            let c_role: String = row.get(5);
            let c_kind: String = row.get(6);
            let c_in_reply_to: Option<String> = row.get(7);
            let c_env: Value = row.get(8);
            let c_received: DateTime<Utc> = row.get(9);
            included_seqs.push(seq);
            if seq > cursor_after {
                cursor_after = seq;
            }
            correspondence.push(json!({
                "seq": seq,
                "receipt_id": receipt_id,
                "origin_site": c_origin,
                "message_id": c_msg_id,
                "from": c_from,
                "delivery_role": c_role,
                "kind": c_kind,
                "in_reply_to": c_in_reply_to,
                "payload": c_env.get("payload").cloned().unwrap_or(Value::Null),
                "attachments": c_env.get("attachments").cloned().unwrap_or_else(|| json!([])),
                "received_at": c_received,
            }));
        }
        // Also advance cursor past the admitted delivery itself if it belongs to this conversation.
        if target_kind == CorrespondentKind::Conversation && delivery_seq > cursor_after {
            cursor_after = delivery_seq;
        }

        // Build pinned immutable input snapshot for this turn.
        let prompt_text = effective_payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let trimmed_prompt = prompt_text.trim();
        let is_compact_cmd = target_kind == CorrespondentKind::Conversation
            && (trimmed_prompt == "/compact"
                || trimmed_prompt
                    .strip_prefix("/compact")
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace)));
        let (turn_kind, compact_through_seq, compact_instructions) = if is_compact_cmd {
            let max_seq: i64 = tx
                .query_one(
                    "SELECT COALESCE(MAX(seq), 0)
                     FROM fed_canonical_history
                     WHERE site_id = $1 AND conversation_address = $2",
                    &[&self.site_id(), &conversation_address],
                )
                .await?
                .get(0);
            let instr = trimmed_prompt
                .strip_prefix("/compact")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            ("compact", Some(max_seq), instr)
        } else {
            ("normal", None, None)
        };

        let turn_id = Uuid::new_v4();
        let mut input_snapshot = json!({
            "request_id": request_id,
            "origin_site": origin_site,
            "origin_message_id": origin_message_id,
            "from": from_address,
            "target_address": target_address,
            "conversation_address": conversation_address,
            "revision": current_revision,
            "content_hash": effective_content_hash,
            "payload": effective_payload,
            "attachments": effective_attachments,
            "correspondence": correspondence,
            "included_delivery_seqs": included_seqs,
            "mailbox_cursor_after": cursor_after,
            "turn_kind": turn_kind,
        });
        if is_compact_cmd {
            input_snapshot["trigger"] = json!("manual");
            input_snapshot["through_seq"] = json!(compact_through_seq.unwrap_or(0));
            input_snapshot["instructions"] = json!(compact_instructions);
        }

        // Commit turn, pending request update, cursor advance, and canonical user message atomically!
        tx.execute(
            "INSERT INTO fed_turns
                (id, site_id, conversation_address, request_id, origin_site, origin_message_id,
                 input_snapshot, included_delivery_seqs, mailbox_cursor_after, turn_kind, status)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'queued')",
            &[
                &turn_id,
                &self.site_id(),
                &conversation_address,
                &request_id,
                &origin_site,
                &origin_message_id,
                &input_snapshot,
                &included_seqs,
                &cursor_after,
                &turn_kind,
            ],
        )
        .await?;

        tx.execute(
            "UPDATE fed_pending_requests
             SET status = 'admitted', conversation_address = $2, admitted_turn_id = $3, updated_at = now()
             WHERE id = $1",
            &[&request_id, &conversation_address, &turn_id],
        )
        .await?;

        tx.execute(
            "UPDATE fed_correspondents
             SET mailbox_cursor = GREATEST(mailbox_cursor, $3), updated_at = now()
             WHERE site_id = $1 AND address = $2",
            &[&self.site_id(), &conversation_address, &cursor_after],
        )
        .await?;

        // Record canonical user turn input in PostgreSQL portable history for normal turns only
        // (`/compact` is a control command and must not pollute canonical transcript).
        if !is_compact_cmd {
            let user_msg_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO fed_canonical_history
                    (id, site_id, conversation_address, turn_id, role, content, artifacts)
                 VALUES ($1, $2, $3, $4, 'user', $5, $6)",
                &[
                    &user_msg_id,
                    &self.site_id(),
                    &conversation_address,
                    &turn_id,
                    &prompt_text,
                    &effective_attachments,
                ],
            )
            .await?;
        }

        // On deferred admission for a remote origin (e.g. inbound hold released or queued request
        // advanced), push a signed updated receipt so the origin learns `bound_child_address` and
        // `admitted_turn_id` and can verify the subsequent `Result`.
        let mut pushed_receipt = false;
        if push_deferred_receipt && origin_site != self.site_id() {
            let local_recipient = Address::from_str(target_address)?;
            let bound_child = if target_kind == CorrespondentKind::Service {
                Some(Address::from_str(&conversation_address)?)
            } else {
                None
            };
            let updated_receipt = DeliveryReceipt {
                receipt_id: md_receipt_id,
                origin_site: origin_site.clone(),
                message_id: origin_message_id.clone(),
                local_recipient,
                delivery_role: md_delivery_role,
                content_hash: md_content_hash,
                status: "admitted".into(),
                pending_request_id: Some(request_id),
                bound_child_address: bound_child,
                admitted_turn_id: Some(turn_id),
                hold_id: None,
                received_at: md_received_at,
            };
            let signed_receipt = self
                .identity
                .sign_receipt(updated_receipt)
                .map_err(FedError::Internal)?;
            let payload_json =
                serde_json::to_value(&signed_receipt).map_err(anyhow::Error::from)?;
            let outbox_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO fed_outbox
                    (id, site_id, kind, target_site, target_recipient, message_id, payload_json)
                 VALUES ($1, $2, 'receipt', $3, $4, $5, $6)",
                &[
                    &outbox_id,
                    &self.site_id(),
                    &origin_site,
                    &target_address,
                    &origin_message_id,
                    &payload_json,
                ],
            )
            .await?;
            pushed_receipt = true;
        }

        Ok((Some(turn_id), pushed_receipt))
    }

    /// Receive a signed deferred admission receipt from a destination peer (`POST /fed/v1/peer/receipt`).
    pub async fn receive_peer_receipt(
        &self,
        expected_peer_site: Option<&str>,
        signed: SignedReceipt,
    ) -> FedResult<()> {
        if let Some(expected) = expected_peer_site
            && expected != signed.signer_site
        {
            return Err(FedError::Forbidden(format!(
                "Peer site {expected} cannot deliver receipt signed by {}",
                signed.signer_site
            )));
        }
        if signed.receipt.origin_site != self.site_id() {
            return Err(FedError::BadRequest(format!(
                "Receipt origin_site {} does not match this site {}",
                signed.receipt.origin_site,
                self.site_id()
            )));
        }
        let peer = self.resolve_peer_site(&signed.signer_site).await.map_err(|_| {
            FedError::Forbidden(format!("Untrusted or unknown receipt signer: {}", signed.signer_site))
        })?;
        if peer.blocked {
            return Err(FedError::Forbidden(format!(
                "Peer site {} is blocked",
                signed.signer_site
            )));
        }
        verify_signed_receipt(&signed, &peer.public_key_b64)
            .map_err(|e| FedError::Forbidden(format!("Receipt verification failed: {e}")))?;

        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;
        Self::apply_receipt_to_origin_delivery_tx(
            &tx,
            self.site_id(),
            &signed.receipt.message_id,
            &signed.receipt.local_recipient.as_canonical(),
            &signed.receipt,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Edit a waiting or held pending request, creating a new immutable revision.
    ///
    /// - Never overwrites original signed mail.
    /// - Serializes against admission via `SELECT ... FOR UPDATE`.
    /// - Invalidates any gate release bound to an older revision/content/attachments hash.
    /// - If admission already won, returns 409 Conflict with `admitted_turn_id`.
    pub async fn edit_pending_request(
        &self,
        actor: &Actor,
        request_id: Uuid,
        body: EditPendingRequestBody,
    ) -> FedResult<EditPendingResponse> {
        let verified_atts = verify_attachments(&body.attachments, None)?;
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;
        let resp = self
            .edit_pending_request_tx(&tx, &actor.address, request_id, &body.payload, &verified_atts)
            .await?;
        tx.commit().await?;
        Ok(resp)
    }

    pub(crate) async fn edit_pending_request_tx(
        &self,
        tx: &Transaction<'_>,
        editor: &Address,
        request_id: Uuid,
        new_payload: &Payload,
        verified_atts: &[VerifiedAttachment],
    ) -> FedResult<EditPendingResponse> {
        let row = tx
            .query_opt(
                "SELECT pr.status, pr.current_revision, pr.admitted_turn_id, md.from_address,
                        pr.target_address
                 FROM fed_pending_requests pr
                 JOIN fed_mailbox_deliveries md ON md.seq = pr.delivery_seq
                 WHERE pr.site_id = $1 AND pr.id = $2
                 FOR UPDATE OF pr",
                &[&self.site_id(), &request_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Pending request {request_id} not found")))?;

        let status: String = row.get(0);
        let current_rev: i32 = row.get(1);
        let admitted_turn_id: Option<Uuid> = row.get(2);
        let original_sender: String = row.get(3);

        if original_sender != editor.as_canonical() {
            return Err(FedError::Forbidden(
                "Only the original sender may edit a pending request".into(),
            ));
        }

        match status.as_str() {
            "admitted" => {
                return Err(FedError::conflict_with_details(
                    "Request already admitted; send a correction message or cancel the turn",
                    json!({
                        "admitted_turn_id": admitted_turn_id,
                        "suggestion": "correction_or_cancellation"
                    }),
                ));
            }
            "withdrawn" | "expired" | "rejected" => {
                return Err(FedError::conflict(format!(
                    "Cannot edit request in terminal state '{status}'"
                )));
            }
            "waiting" | "held" => {}
            other => {
                return Err(FedError::conflict(format!(
                    "Unexpected request status '{other}'"
                )));
            }
        }

        store_attachments_tx(tx, self.site_id(), verified_atts).await?;
        let manifests: Vec<AttachmentManifest> =
            verified_atts.iter().map(|a| a.manifest.clone()).collect();
        let payload_json = serde_json::to_value(new_payload).map_err(anyhow::Error::from)?;
        let atts_json = serde_json::to_value(&manifests).map_err(anyhow::Error::from)?;
        let new_content_hash = canonical_hash(&json!({
            "revision": current_rev + 1,
            "payload": new_payload,
            "attachments": manifests,
        }))?;
        let new_atts_hash = attachments_hash(&manifests)?;
        let next_rev = current_rev + 1;

        let rev_id = Uuid::new_v4();
        tx.execute(
            "INSERT INTO fed_request_revisions
                (id, request_id, revision, payload_json, attachments_json,
                 content_hash, attachments_hash, edited_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &[
                &rev_id,
                &request_id,
                &next_rev,
                &payload_json,
                &atts_json,
                &new_content_hash,
                &new_atts_hash,
                &editor.as_canonical(),
            ],
        )
        .await?;

        tx.execute(
            "UPDATE fed_pending_requests
             SET current_revision = $2,
                 effective_payload = $3,
                 effective_attachments = $4,
                 effective_content_hash = $5,
                 effective_attachments_hash = $6,
                 updated_at = now()
             WHERE id = $1",
            &[
                &request_id,
                &next_rev,
                &payload_json,
                &atts_json,
                &new_content_hash,
                &new_atts_hash,
            ],
        )
        .await?;

        // Changing content invalidates any existing release or hold bound to older revision/hashes!
        // If the request is currently held, create a fresh pending hold bound to the new revision/hashes
        // so stale bridge decisions cannot release modified content.
        let invalidated = tx
            .execute(
                "UPDATE fed_holds
                 SET status = 'invalidated', decided_at = now()
                 WHERE site_id = $1 AND pending_request_id = $2
                   AND status IN ('pending', 'released')
                   AND (revision <> $3 OR content_hash <> $4 OR attachments_hash <> $5)",
                &[
                    &self.site_id(),
                    &request_id,
                    &next_rev,
                    &new_content_hash,
                    &new_atts_hash,
                ],
            )
            .await?;

        if status == "held" {
            let pr_row = tx
                .query_one(
                    "SELECT message_id, target_address, recipients_hash
                     FROM fed_pending_requests WHERE id = $1",
                    &[&request_id],
                )
                .await?;
            let msg_id: String = pr_row.get(0);
            let target_addr: String = pr_row.get(1);
            let recip_hash: String = pr_row.get(2);
            let new_hold_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO fed_holds
                    (id, site_id, direction, message_id, pending_request_id, target_address,
                     revision, content_hash, recipients_hash, attachments_hash, reason, status)
                 VALUES ($1, $2, 'inbound', $3, $4, $5, $6, $7, $8, $9,
                         'Re-held after revision edit; prior release invalidated', 'pending')",
                &[
                    &new_hold_id,
                    &self.site_id(),
                    &msg_id,
                    &request_id,
                    &target_addr,
                    &next_rev,
                    &new_content_hash,
                    &recip_hash,
                    &new_atts_hash,
                ],
            )
            .await?;
        }

        Ok(EditPendingResponse {
            status: "confirmed".into(),
            request_id: Some(request_id),
            revision: Some(next_rev),
            content_hash: Some(new_content_hash),
            invalidated_holds: Some(invalidated),
        })
    }

    /// Withdraw a waiting or held pending request permanently.
    ///
    /// - Serializes against admission via `SELECT ... FOR UPDATE`.
    /// - If withdrawal wins, retries of the original envelope CANNOT resurrect it.
    /// - If admission already won, returns 409 Conflict with `admitted_turn_id`.
    pub async fn withdraw_pending_request(
        &self,
        actor: &Actor,
        request_id: Uuid,
    ) -> FedResult<WithdrawPendingResponse> {
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;
        let resp = self
            .withdraw_pending_request_tx(&tx, &actor.address, request_id)
            .await?;
        tx.commit().await?;
        Ok(resp)
    }

    pub(crate) async fn withdraw_pending_request_tx(
        &self,
        tx: &Transaction<'_>,
        requester: &Address,
        request_id: Uuid,
    ) -> FedResult<WithdrawPendingResponse> {
        let row = tx
            .query_opt(
                "SELECT pr.status, pr.admitted_turn_id, md.from_address
                 FROM fed_pending_requests pr
                 JOIN fed_mailbox_deliveries md ON md.seq = pr.delivery_seq
                 WHERE pr.site_id = $1 AND pr.id = $2
                 FOR UPDATE OF pr",
                &[&self.site_id(), &request_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Pending request {request_id} not found")))?;

        let status: String = row.get(0);
        let admitted_turn_id: Option<Uuid> = row.get(1);
        let original_sender: String = row.get(2);

        if original_sender != requester.as_canonical() {
            return Err(FedError::Forbidden(
                "Only the original sender may withdraw a pending request".into(),
            ));
        }

        match status.as_str() {
            "admitted" => {
                return Err(FedError::conflict_with_details(
                    "Request already admitted; request turn cancellation instead",
                    json!({
                        "admitted_turn_id": admitted_turn_id,
                        "suggestion": "cancel_turn"
                    }),
                ));
            }
            "withdrawn" => {
                return Ok(WithdrawPendingResponse {
                    status: "withdrawn".into(),
                    request_id: Some(request_id),
                });
            }
            "expired" | "rejected" => {
                return Err(FedError::conflict(format!(
                    "Request already in terminal state '{status}'"
                )));
            }
            "waiting" | "held" => {}
            other => {
                return Err(FedError::conflict(format!(
                    "Unexpected request status '{other}'"
                )));
            }
        }

        tx.execute(
            "UPDATE fed_pending_requests SET status = 'withdrawn', updated_at = now() WHERE id = $1",
            &[&request_id],
        )
        .await?;

        // Invalidate any pending holds for this withdrawn request.
        tx.execute(
            "UPDATE fed_holds SET status = 'invalidated', decided_at = now()
             WHERE site_id = $1 AND pending_request_id = $2 AND status = 'pending'",
            &[&self.site_id(), &request_id],
        )
        .await?;

        Ok(WithdrawPendingResponse {
            status: "withdrawn".into(),
            request_id: Some(request_id),
        })
    }

    /// Request an edit or withdrawal on a remote peer (marked `requested` until confirmed).
    pub async fn request_remote_control(
        &self,
        actor: &Actor,
        target_recipient: &Address,
        message_id: &str,
        action: PeerControlAction,
    ) -> FedResult<Value> {
        if actor.address.site != self.site_id() {
            return Err(FedError::Forbidden("Actor not from this site".into()));
        }
        let client = self.db.connect().await?;
        let outbox_id = Uuid::new_v4();
        let payload_json = serde_json::to_value(&action).map_err(anyhow::Error::from)?;
        client
            .execute(
                "INSERT INTO fed_outbox
                    (id, site_id, kind, target_site, target_recipient, message_id, payload_json)
                 VALUES ($1, $2, 'control', $3, $4, $5, $6)",
                &[
                    &outbox_id,
                    &self.site_id(),
                    &target_recipient.site,
                    &target_recipient.as_canonical(),
                    &message_id,
                    &payload_json,
                ],
            )
            .await?;
        self.notify_outbox();
        Ok(json!({
            "status": "requested",
            "outbox_id": outbox_id,
            "message_id": message_id,
            "target_recipient": target_recipient,
        }))
    }

    /// Handle incoming peer control action (`POST /fed/v1/peer/control`).
    pub async fn handle_peer_control(
        &self,
        peer_site: Option<&str>,
        action: PeerControlAction,
    ) -> FedResult<Value> {
        let mut client = self.db.connect().await?;
        let tx = client.transaction().await?;
        let result = match action {
            PeerControlAction::Edit {
                origin_site,
                message_id,
                target_address,
                edited_by,
                payload,
                attachments,
            } => {
                if let Some(peer) = peer_site
                    && peer != origin_site
                {
                    return Err(FedError::Forbidden("Peer mismatch".into()));
                }
                if edited_by.site != origin_site {
                    return Err(FedError::Forbidden("Origin cannot speak for editor".into()));
                }
                let req_id: Uuid = tx
                    .query_opt(
                        "SELECT id FROM fed_pending_requests
                         WHERE site_id = $1 AND origin_site = $2 AND message_id = $3 AND target_address = $4",
                        &[
                            &self.site_id(),
                            &origin_site,
                            &message_id,
                            &target_address.as_canonical(),
                        ],
                    )
                    .await?
                    .ok_or_else(|| FedError::NotFound("Pending request not found".into()))?
                    .get(0);
                let verified = verify_attachments(&attachments, None)?;
                let resp = self
                    .edit_pending_request_tx(&tx, &edited_by, req_id, &payload, &verified)
                    .await?;
                serde_json::to_value(resp).map_err(anyhow::Error::from)?
            }
            PeerControlAction::Withdraw {
                origin_site,
                message_id,
                target_address,
                requested_by,
            } => {
                if let Some(peer) = peer_site
                    && peer != origin_site
                {
                    return Err(FedError::Forbidden("Peer mismatch".into()));
                }
                if requested_by.site != origin_site {
                    return Err(FedError::Forbidden("Origin cannot speak for requester".into()));
                }
                let req_id: Uuid = tx
                    .query_opt(
                        "SELECT id FROM fed_pending_requests
                         WHERE site_id = $1 AND origin_site = $2 AND message_id = $3 AND target_address = $4",
                        &[
                            &self.site_id(),
                            &origin_site,
                            &message_id,
                            &target_address.as_canonical(),
                        ],
                    )
                    .await?
                    .ok_or_else(|| FedError::NotFound("Pending request not found".into()))?
                    .get(0);
                let resp = self
                    .withdraw_pending_request_tx(&tx, &requested_by, req_id)
                    .await?;
                serde_json::to_value(resp).map_err(anyhow::Error::from)?
            }
        };
        tx.commit().await?;
        Ok(result)
    }

    /// Correlate an incoming `Result` envelope with the originating `job_request` delivery.
    ///
    /// Section 6: "If the result arrives before the receipt identifying the child, store it and
    /// reconcile the link rather than dropping it or declaring an unverified completion."
    async fn correlate_result_tx(&self, tx: &Transaction<'_>, env: &Envelope) -> FedResult<()> {
        let Some(req_msg_id) = env
            .payload
            .request_message_id
            .as_deref()
            .or(env.in_reply_to.as_deref())
        else {
            return Ok(());
        };
        let outcome = env
            .payload
            .outcome
            .unwrap_or(TurnOutcome::Completed)
            .as_str()
            .to_owned();
        let payload_json = serde_json::to_value(&env.payload).map_err(anyhow::Error::from)?;

        // Record in fed_pending_correlations idempotently first (so it is never dropped).
        let corr_id = Uuid::new_v4();
        tx.execute(
            "INSERT INTO fed_pending_correlations
                (id, site_id, request_message_id, result_origin_site, result_message_id,
                 result_from, outcome, result_payload, reconciled)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, false)
             ON CONFLICT (site_id, result_origin_site, result_message_id) DO NOTHING",
            &[
                &corr_id,
                &self.site_id(),
                &req_msg_id,
                &env.origin_site,
                &env.message_id,
                &env.from.as_canonical(),
                &outcome,
                &payload_json,
            ],
        )
        .await?;

        Self::try_reconcile_correlations_for_request_tx(tx, self.site_id(), req_msg_id).await
    }

    /// Apply a delivery receipt to `fed_origin_deliveries` and reconcile any out-of-order
    /// `Result` messages that arrived before the receipt identified the child conversation!
    pub(crate) async fn apply_receipt_to_origin_delivery_tx(
        tx: &Transaction<'_>,
        site_id: &str,
        message_id: &str,
        recipient_address: &str,
        receipt: &DeliveryReceipt,
    ) -> FedResult<()> {
        let mapped_status = match receipt.status.as_str() {
            "held" => "held_for_decision",
            "waiting" => "delivered_waiting",
            "admitted" => "admitted_waiting_for_worker",
            "withdrawn" => "withdrawn",
            "expired" => "expired",
            "rejected" => "rejected",
            _ => "delivered",
        };
        let child_str = receipt
            .bound_child_address
            .as_ref()
            .map(Address::as_canonical);
        let receipt_id_str = receipt.receipt_id.to_string();

        // Only update status if a verified result has not already finalized this delivery.
        tx.execute(
            "UPDATE fed_origin_deliveries
             SET status = CASE WHEN result_verified THEN status ELSE $4 END,
                 remote_receipt_id = $5,
                 bound_child_address = COALESCE($6, bound_child_address),
                 pending_request_id = COALESCE($7, pending_request_id),
                 admitted_turn_id = COALESCE($8, admitted_turn_id),
                 last_error = NULL,
                 updated_at = now()
             WHERE site_id = $1 AND message_id = $2 AND recipient_address = $3",
            &[
                &site_id,
                &message_id,
                &recipient_address,
                &mapped_status,
                &receipt_id_str,
                &child_str,
                &receipt.pending_request_id,
                &receipt.admitted_turn_id,
            ],
        )
        .await?;

        // Reconcile any out-of-order result that arrived before this receipt!
        Self::try_reconcile_correlations_for_request_tx(tx, site_id, message_id).await
    }

    /// Reconcile stored `fed_pending_correlations` against the origin delivery's expected responder
    /// (`bound_child_address`, or direct conversation `recipient_address` if no child was spawned).
    pub(crate) async fn try_reconcile_correlations_for_request_tx(
        tx: &Transaction<'_>,
        site_id: &str,
        request_message_id: &str,
    ) -> FedResult<()> {
        let delivery = tx
            .query_opt(
                "SELECT id, recipient_address, bound_child_address, remote_receipt_id
                 FROM fed_origin_deliveries
                 WHERE site_id = $1 AND message_id = $2 AND role = 'to'
                 FOR UPDATE",
                &[&site_id, &request_message_id],
            )
            .await?;
        let Some(delivery) = delivery else {
            return Ok(());
        };
        let delivery_id: Uuid = delivery.get(0);
        let target_address: String = delivery.get(1);
        let bound_child: Option<String> = delivery.get(2);
        let remote_receipt_id: Option<String> = delivery.get(3);

        let pending_corrs = tx
            .query(
                "SELECT id, result_message_id, result_from
                 FROM fed_pending_correlations
                 WHERE site_id = $1 AND request_message_id = $2 AND reconciled = false
                 ORDER BY created_at ASC",
                &[&site_id, &request_message_id],
            )
            .await?;

        for corr in pending_corrs {
            let corr_id: Uuid = corr.get(0);
            let result_msg_id: String = corr.get(1);
            let result_from: String = corr.get(2);

            // A result is verified ONLY if:
            // - It matches the exact `bound_child_address` confirmed by the destination receipt, OR
            // - It matches the direct `target_address` itself (direct conversation job, not a service child).
            let matches_expected = match &bound_child {
                Some(child) => result_from == *child,
                None => result_from == target_address && remote_receipt_id.is_some(),
            };
            if matches_expected {
                tx.execute(
                    "UPDATE fed_pending_correlations SET reconciled = true WHERE id = $1",
                    &[&corr_id],
                )
                .await?;
                tx.execute(
                    "UPDATE fed_origin_deliveries
                     SET status = 'finished',
                         result_message_id = $2,
                         result_verified = true,
                         updated_at = now()
                     WHERE id = $1",
                    &[&delivery_id, &result_msg_id],
                )
                .await?;
                break;
            }
        }
        Ok(())
    }

    /// Query sender-facing status of a message submitted on this site (`GET /fed/v1/messages/{id}`).
    pub async fn get_message_status(&self, message_id: &str) -> FedResult<SubmitMessageResponse> {
        let client = self.db.connect().await?;
        let env_row = client
            .query_opt(
                "SELECT origin_site, from_address, content_hash
                 FROM fed_envelopes
                 WHERE site_id = $1 AND origin_site = $1 AND message_id = $2",
                &[&self.site_id(), &message_id],
            )
            .await?
            .ok_or_else(|| FedError::NotFound(format!("Message {message_id} not found")))?;
        let origin_site: String = env_row.get(0);
        let from_str: String = env_row.get(1);
        let content_hash: String = env_row.get(2);

        let rows = client
            .query(
                "SELECT d.id, d.recipient_address, d.role, d.status, d.remote_receipt_id,
                        d.bound_child_address, d.pending_request_id, d.admitted_turn_id,
                        d.result_message_id, d.result_verified
                 FROM fed_origin_deliveries d
                 WHERE d.site_id = $1 AND d.message_id = $2
                 ORDER BY d.created_at ASC",
                &[&self.site_id(), &message_id],
            )
            .await?;

        let mut deliveries = Vec::with_capacity(rows.len());
        for row in rows {
            let delivery_id: Uuid = row.get(0);
            let recip_str: String = row.get(1);
            let role: String = row.get(2);
            let mut raw_status: String = row.get(3);
            let remote_receipt_id: Option<String> = row.get(4);
            let bound_child_str: Option<String> = row.get(5);
            let pending_request_id: Option<Uuid> = row.get(6);
            let mut admitted_turn_id: Option<Uuid> = row.get(7);
            let result_message_id: Option<String> = row.get(8);
            let result_verified: bool = row.get(9);

            // For local pending requests / turns, enrich live state directly from local tables.
            if let Some(req_id) = pending_request_id
                && let Some(pr) = client
                    .query_opt(
                        "SELECT status, admitted_turn_id FROM fed_pending_requests
                         WHERE site_id = $1 AND id = $2",
                        &[&self.site_id(), &req_id],
                    )
                    .await?
            {
                let pr_status: String = pr.get(0);
                admitted_turn_id = pr.get(1);
                raw_status = match pr_status.as_str() {
                    "held" => "held_for_decision".into(),
                    "waiting" => "delivered_waiting".into(),
                    "withdrawn" => "withdrawn".into(),
                    "expired" => "expired".into(),
                    "rejected" => "rejected".into(),
                    "admitted" => "admitted_waiting_for_worker".into(),
                    other => other.to_owned(),
                };
            }
            if let Some(turn_id) = admitted_turn_id
                && let Some(turn_row) = client
                    .query_opt(
                        "SELECT status FROM fed_turns WHERE site_id = $1 AND id = $2",
                        &[&self.site_id(), &turn_id],
                    )
                    .await?
            {
                let turn_status: String = turn_row.get(0);
                raw_status = match turn_status.as_str() {
                    "queued" | "claimed" => "admitted_waiting_for_worker".into(),
                    "running" | "reconciling" => "running".into(),
                    "completed" | "failed" | "cancelled" | "uncertain" => "finished".into(),
                    other => other.to_owned(),
                };
            }

            let hold_id: Option<Uuid> = client
                .query_opt(
                    "SELECT id FROM fed_holds
                     WHERE site_id = $1 AND status = 'pending'
                       AND (origin_delivery_id = $2 OR pending_request_id = $3)
                     ORDER BY created_at DESC LIMIT 1",
                    &[&self.site_id(), &delivery_id, &pending_request_id],
                )
                .await?
                .map(|r| r.get(0));

            let state = match raw_status.as_str() {
                "held_for_decision" | "held" => SenderState::HeldForDecision,
                "pending_delivery" | "delivering_local" => SenderState::PendingDelivery,
                "delivered_waiting" | "waiting" | "delivered" => SenderState::DeliveredWaiting,
                "admitted_waiting_for_worker" | "admitted" => SenderState::AdmittedWaitingForWorker,
                "running" => SenderState::Running,
                "finished" => SenderState::Finished,
                "withdrawn" => SenderState::Withdrawn,
                "expired" => SenderState::Expired,
                _ => SenderState::Rejected,
            };

            deliveries.push(OriginDeliveryStatus {
                delivery_id,
                recipient: Address::from_str(&recip_str)?,
                role,
                state,
                raw_status,
                remote_receipt_id,
                bound_child_address: bound_child_str
                    .as_deref()
                    .map(Address::from_str)
                    .transpose()?,
                pending_request_id,
                admitted_turn_id,
                result_message_id,
                result_verified,
                hold_id,
            });
        }

        Ok(SubmitMessageResponse {
            message_id: message_id.to_owned(),
            origin_site,
            from: Address::from_str(&from_str)?,
            content_hash,
            deliveries,
        })
    }

    /// Fetch mailbox correspondence for a local correspondent after `after_cursor`.
    /// **Misakas NEVER marks mail read.**
    pub async fn fetch_mailbox(
        &self,
        local_recipient: &Address,
        after_cursor: i64,
        limit: i64,
    ) -> FedResult<Vec<MailboxEntry>> {
        let client = self.db.connect().await?;
        let limit = limit.clamp(1, 500);
        let rows = client
            .query(
                "SELECT md.seq, md.receipt_id, md.origin_site, md.message_id, md.from_address,
                        md.delivery_role, md.kind, md.in_reply_to, md.bound_child_address,
                        e.envelope_json, md.received_at
                 FROM fed_mailbox_deliveries md
                 JOIN fed_envelopes e
                   ON e.site_id = md.site_id
                  AND e.origin_site = md.origin_site
                  AND e.message_id = md.message_id
                 WHERE md.site_id = $1
                   AND md.local_recipient = $2
                   AND md.seq > $3
                 ORDER BY md.seq ASC
                 LIMIT $4",
                &[
                    &self.site_id(),
                    &local_recipient.as_canonical(),
                    &after_cursor,
                    &limit,
                ],
            )
            .await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let env_json: Value = row.get(9);
            let env: Envelope = serde_json::from_value(env_json).map_err(anyhow::Error::from)?;
            let bound_child: Option<String> = row.get(8);
            out.push(MailboxEntry {
                seq: row.get(0),
                receipt_id: row.get(1),
                origin_site: row.get(2),
                message_id: row.get(3),
                from: Address::from_str(row.get::<_, &str>(4))?,
                delivery_role: row.get(5),
                kind: MessageKind::from_str(row.get::<_, &str>(6))?,
                in_reply_to: row.get(7),
                bound_child_address: bound_child
                    .as_deref()
                    .map(Address::from_str)
                    .transpose()?,
                payload: env.payload,
                attachments: env.attachments,
                received_at: row.get(10),
            });
        }
        Ok(out)
    }
}
