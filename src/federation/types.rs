//! Core domain types for the Misakas federation agent framework (`docs/harness-design.md`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

/// Current version of the federation JSON envelope.
pub const ENVELOPE_VERSION: u32 = 1;

/// An addressable correspondent: `<local>@<site>` (e.g. `review@site-b`, `review-42@site-b`, `alice@site-a`).
/// A conversation address is NOT a worker process, OS account, or credential.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address {
    pub local: String,
    pub site: String,
}

impl Address {
    pub fn new(local: impl Into<String>, site: impl Into<String>) -> anyhow::Result<Self> {
        let local = local.into();
        let site = site.into();
        Self::validate_part(&local, "local")?;
        Self::validate_part(&site, "site")?;
        Ok(Self { local, site })
    }

    fn validate_part(part: &str, kind: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !part.is_empty() && part.len() <= 128,
            "Invalid address {kind} length"
        );
        anyhow::ensure!(
            part.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
            "Invalid characters in address {kind}: {part:?}"
        );
        Ok(())
    }

    pub fn as_canonical(&self) -> String {
        format!("{}@{}", self.local, self.site)
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.local, self.site)
    }
}

impl FromStr for Address {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (local, site) = s
            .split_once('@')
            .ok_or_else(|| anyhow::anyhow!("Address must be in local@site form: {s:?}"))?;
        anyhow::ensure!(
            !site.contains('@'),
            "Address must contain a single '@': {s:?}"
        );
        Self::new(local, site)
    }
}

impl Serialize for Address {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_canonical())
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Address::from_str(&s).map_err(serde::de::Error::custom)
    }
}

/// Kind of local correspondent registered at a site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorrespondentKind {
    Human,
    Conversation,
    Service,
}

impl CorrespondentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Conversation => "conversation",
            Self::Service => "service",
        }
    }
}

impl FromStr for CorrespondentKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "human" => Ok(Self::Human),
            "conversation" => Ok(Self::Conversation),
            "service" => Ok(Self::Service),
            other => anyhow::bail!("Unknown correspondent kind: {other}"),
        }
    }
}

/// V1 message kinds.
/// - `job_request`: has exactly one direct (`To`) agent target.
/// - `message`: ordinary correspondence (questions, progress updates, notes).
/// - `result`: reports a terminal job outcome (one per completed/failed/cancelled/uncertain job turn).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    JobRequest,
    Message,
    Result,
}

impl MessageKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::JobRequest => "job_request",
            Self::Message => "message",
            Self::Result => "result",
        }
    }
}

impl FromStr for MessageKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "job_request" => Ok(Self::JobRequest),
            "message" => Ok(Self::Message),
            "result" => Ok(Self::Result),
            other => anyhow::bail!("Unknown message kind: {other}"),
        }
    }
}

/// Attachment metadata listed in the signed envelope manifest.
/// Destination verifies attachment bytes against `sha256` before accepting or using them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentManifest {
    pub name: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// Attachment payload transported alongside a signed envelope (base64-encoded bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentUpload {
    pub name: String,
    pub media_type: String,
    pub sha256: String,
    pub content_b64: String,
}

/// Terminal outcome of an admitted turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Failed,
    Cancelled,
    Uncertain,
}

impl TurnOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Uncertain => "uncertain",
        }
    }
}

impl FromStr for TurnOutcome {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "uncertain" => Ok(Self::Uncertain),
            other => anyhow::bail!("Unknown turn outcome: {other}"),
        }
    }
}

/// Typed payload carried inside a V1 envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payload {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<TurnOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_message_id: Option<String>,
    /// On the local Studio path, references the canonical final message already displayed
    /// rather than adding a duplicate answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_message_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

/// V1 versioned JSON envelope (unsigned core signed by the origin site's Ed25519 key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub version: u32,
    pub origin_site: String,
    pub message_id: String,
    pub from: Address,
    pub to: Vec<Address>,
    #[serde(default)]
    pub cc: Vec<Address>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
    pub issued_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    pub kind: MessageKind,
    pub payload: Payload,
    #[serde(default)]
    pub attachments: Vec<AttachmentManifest>,
}

impl Envelope {
    /// Validate V1 envelope invariants.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.version == ENVELOPE_VERSION,
            "Unsupported envelope version: {}",
            self.version
        );
        anyhow::ensure!(!self.message_id.trim().is_empty(), "Empty message_id");
        anyhow::ensure!(
            self.from.site == self.origin_site,
            "Origin site {} cannot speak for From {}",
            self.origin_site,
            self.from
        );
        anyhow::ensure!(!self.to.is_empty(), "Envelope must have at least one To recipient");
        if self.kind == MessageKind::JobRequest {
            anyhow::ensure!(
                self.to.len() == 1,
                "A job_request must have exactly one direct To agent target (got {})",
                self.to.len()
            );
        }
        Ok(())
    }

    /// Compute **Reply** recipients: targets the actual sender (`From`), empty `Cc`.
    pub fn reply_recipients(&self) -> (Vec<Address>, Vec<Address>) {
        (vec![self.from.clone()], Vec::new())
    }

    /// Compute **Reply All** recipients (default for job `Result`):
    /// - `To`: the actual sender (`original.from`)
    /// - `Cc`: retains other original recipients (`to` and `cc`), removing:
    ///   - the `responder` itself
    ///   - `original.from` (already in `To`)
    ///   - duplicates (preserving stable order)
    ///   - `parent_service` when a child conversation replies for a service address (e.g.
    ///     `review-42@B` replying for `review@B` does NOT copy `review@B` back into the thread).
    pub fn reply_all_recipients(
        &self,
        responder: &Address,
        parent_service: Option<&Address>,
    ) -> (Vec<Address>, Vec<Address>) {
        let to = vec![self.from.clone()];
        let mut seen = BTreeSet::new();
        seen.insert(self.from.clone());
        seen.insert(responder.clone());
        if let Some(service) = parent_service {
            seen.insert(service.clone());
        }
        let mut cc = Vec::new();
        for addr in self.to.iter().chain(self.cc.iter()) {
            if seen.insert(addr.clone()) {
                cc.push(addr.clone());
            }
        }
        (to, cc)
    }
}

/// Envelope paired with its origin Ed25519 signature over the canonical JSON representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedEnvelope {
    pub envelope: Envelope,
    pub content_hash: String,
    pub signature_b64: String,
}

/// Sender-facing state table from Section 3 of `docs/harness-design.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SenderState {
    /// A human hold prevents dispatch or admission. A release is required.
    HeldForDecision,
    /// Outbound queued for remote delivery (acknowledgement not yet received; NOT a failure report).
    PendingDelivery,
    /// The destination has the request but has not admitted it. Its sender can edit or withdraw it.
    DeliveredWaiting,
    /// A turn exists and its input is fixed, even if no worker is free yet.
    AdmittedWaitingForWorker,
    /// Worker is executing the turn.
    Running,
    /// Turn reached a committed terminal outcome (`completed`, `failed`, `cancelled`, `uncertain`).
    Finished,
    /// Request was withdrawn before admission.
    Withdrawn,
    /// Request expired before admission.
    Expired,
    /// Request or hold was rejected.
    Rejected,
}

/// Receipt returned by a destination site upon recording delivery (and any immediate admission).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryReceipt {
    pub receipt_id: Uuid,
    pub origin_site: String,
    pub message_id: String,
    pub local_recipient: Address,
    pub delivery_role: String,
    pub content_hash: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_request_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_child_address: Option<Address>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_turn_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_id: Option<Uuid>,
    pub received_at: DateTime<Utc>,
}

/// Published directory entry returned by `discover(query)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectoryResource {
    pub address: Address,
    pub site_id: String,
    pub kind: CorrespondentKind,
    pub description: String,
    #[serde(default)]
    pub capabilities: Value,
    pub site_endpoint: String,
    pub site_public_key: String,
    pub refreshed_at: DateTime<Utc>,
}

/// Authenticated actor calling the Misakas API.
#[derive(Debug, Clone)]
pub struct Actor {
    pub address: Address,
    pub is_human: bool,
    pub user_id: Option<Uuid>,
}

/// Domain errors mapped cleanly to HTTP status codes.
#[derive(Debug)]
pub enum FedError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict {
        message: String,
        details: Option<Value>,
    },
    Unavailable(String),
    Internal(anyhow::Error),
}

impl FedError {
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict {
            message: message.into(),
            details: None,
        }
    }

    pub fn conflict_with_details(message: impl Into<String>, details: Value) -> Self {
        Self::Conflict {
            message: message.into(),
            details: Some(details),
        }
    }
}

impl fmt::Display for FedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(m) => write!(f, "bad request: {m}"),
            Self::Unauthorized(m) => write!(f, "unauthorized: {m}"),
            Self::Forbidden(m) => write!(f, "forbidden: {m}"),
            Self::NotFound(m) => write!(f, "not found: {m}"),
            Self::Conflict { message, .. } => write!(f, "conflict: {message}"),
            Self::Unavailable(m) => write!(f, "unavailable: {m}"),
            Self::Internal(e) => write!(f, "internal error: {e:#}"),
        }
    }
}

impl std::error::Error for FedError {}

impl From<anyhow::Error> for FedError {
    fn from(value: anyhow::Error) -> Self {
        Self::Internal(value)
    }
}

impl From<tokio_postgres::Error> for FedError {
    fn from(value: tokio_postgres::Error) -> Self {
        Self::Internal(value.into())
    }
}

pub type FedResult<T> = Result<T, FedError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_all_removes_responder_duplicates_and_parent_service() {
        let env = Envelope {
            version: 1,
            origin_site: "site-a".into(),
            message_id: "m1".into(),
            from: "planner@site-a".parse().unwrap(),
            to: vec!["review@site-b".parse().unwrap()],
            cc: vec![
                "alice@site-a".parse().unwrap(),
                "alice@site-a".parse().unwrap(),
                "planner@site-a".parse().unwrap(),
            ],
            in_reply_to: None,
            references: vec![],
            issued_at: Utc::now(),
            expires_at: None,
            kind: MessageKind::JobRequest,
            payload: Payload {
                text: "Review this PR".into(),
                model: None,
                harness: None,
                outcome: None,
                turn_id: None,
                request_message_id: None,
                canonical_message_id: None,
                metadata: None,
            },
            attachments: vec![],
        };
        let child: Address = "review-42@site-b".parse().unwrap();
        let service: Address = "review@site-b".parse().unwrap();
        let (to, cc) = env.reply_all_recipients(&child, Some(&service));
        assert_eq!(to, vec!["planner@site-a".parse::<Address>().unwrap()]);
        assert_eq!(cc, vec!["alice@site-a".parse::<Address>().unwrap()]);

        let (reply_to, reply_cc) = env.reply_recipients();
        assert_eq!(reply_to, vec!["planner@site-a".parse::<Address>().unwrap()]);
        assert!(reply_cc.is_empty());
    }

    #[test]
    fn job_request_requires_exactly_one_direct_target() {
        let mut env = Envelope {
            version: 1,
            origin_site: "site-a".into(),
            message_id: "m1".into(),
            from: "planner@site-a".parse().unwrap(),
            to: vec![
                "review@site-b".parse().unwrap(),
                "other@site-b".parse().unwrap(),
            ],
            cc: vec![],
            in_reply_to: None,
            references: vec![],
            issued_at: Utc::now(),
            expires_at: None,
            kind: MessageKind::JobRequest,
            payload: Payload {
                text: "hello".into(),
                model: None,
                harness: None,
                outcome: None,
                turn_id: None,
                request_message_id: None,
                canonical_message_id: None,
                metadata: None,
            },
            attachments: vec![],
        };
        assert!(env.validate().is_err());
        env.to.truncate(1);
        assert!(env.validate().is_ok());
        env.from = "spoof@site-c".parse().unwrap();
        assert!(env.validate().is_err());
    }
}
