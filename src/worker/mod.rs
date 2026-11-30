//! Misakas HTTP worker contract and harness adapter framework (`docs/harness-design.md` Section 5).
//!
//! Adapters (`misaka-codex`, `misaka-meka`, or test harnesses) communicate with their site's
//! Misakas server EXCLUSIVELY over HTTP — never SQL.

pub mod codex_adapter;
pub mod meka_adapter;
pub mod mock_adapter;

use crate::federation::mail::MailboxEntry;
use crate::federation::types::{Address, AttachmentUpload, TurnOutcome};
use crate::federation::worker_api::{
    CanonicalMessage, CheckpointRequest, CheckpointResponse, ClaimTurnRequest, ClaimedTurn,
    DispatchAck, FinishTurnRequest, FinishTurnResponse, RenewLeaseRequest, RenewLeaseResponse,
    TurnSteerDirective,
};
use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use uuid::Uuid;

/// Pure HTTP client speaking the Misakas worker contract to a single site server.
#[derive(Clone)]
pub struct WorkerClient {
    base_url: String,
    token: Option<String>,
    http: reqwest::Client,
}

impl WorkerClient {
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            token,
            http,
        })
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(tok) = &self.token {
            req.bearer_auth(tok)
        } else {
            req
        }
    }

    pub async fn claim(&self, req: &ClaimTurnRequest) -> Result<Option<ClaimedTurn>> {
        let url = format!("{}/fed/v1/worker/claim", self.base_url);
        let resp = self
            .apply_auth(self.http.post(&url))
            .json(req)
            .send()
            .await
            .context("POST /fed/v1/worker/claim")?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("claim failed ({status}): {text}");
        }
        Ok(Some(resp.json().await?))
    }

    /// MUST be called BEFORE invoking the native harness!
    pub async fn mark_dispatched(&self, attempt_id: Uuid) -> Result<DispatchAck> {
        let url = format!(
            "{}/fed/v1/worker/attempts/{attempt_id}/dispatch",
            self.base_url
        );
        let resp = self
            .apply_auth(self.http.post(&url))
            .send()
            .await
            .context("POST /fed/v1/worker/attempts/{id}/dispatch")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("mark_dispatched failed ({status}): {text}");
        }
        Ok(resp.json().await?)
    }

    pub async fn renew(
        &self,
        attempt_id: Uuid,
        lease_seconds: i64,
    ) -> Result<RenewLeaseResponse> {
        let url = format!("{}/fed/v1/worker/attempts/{attempt_id}/renew", self.base_url);
        let resp = self
            .apply_auth(self.http.post(&url))
            .json(&RenewLeaseRequest { lease_seconds })
            .send()
            .await
            .context("POST /fed/v1/worker/attempts/{id}/renew")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("renew failed ({status}): {text}");
        }
        Ok(resp.json().await?)
    }

    pub async fn checkpoint(
        &self,
        attempt_id: Uuid,
        req: &CheckpointRequest,
    ) -> Result<CheckpointResponse> {
        let url = format!(
            "{}/fed/v1/worker/attempts/{attempt_id}/checkpoint",
            self.base_url
        );
        let resp = self
            .apply_auth(self.http.post(&url))
            .json(req)
            .send()
            .await
            .context("POST /fed/v1/worker/attempts/{id}/checkpoint")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("checkpoint failed ({status}): {text}");
        }
        Ok(resp.json().await?)
    }

    pub async fn finish(
        &self,
        attempt_id: Uuid,
        req: &FinishTurnRequest,
    ) -> Result<FinishTurnResponse> {
        let url = format!(
            "{}/fed/v1/worker/attempts/{attempt_id}/finish",
            self.base_url
        );
        let resp = self
            .apply_auth(self.http.post(&url))
            .json(req)
            .send()
            .await
            .context("POST /fed/v1/worker/attempts/{id}/finish")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("finish failed ({status}): {text}");
        }
        Ok(resp.json().await?)
    }

    pub async fn fetch_mailbox(
        &self,
        conversation_address: &Address,
        after_cursor: i64,
    ) -> Result<Vec<MailboxEntry>> {
        let url = format!(
            "{}/fed/v1/conversations/{}/mailbox?after_cursor={after_cursor}",
            self.base_url,
            conversation_address.as_canonical()
        );
        let resp = self.apply_auth(self.http.get(&url)).send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("fetch_mailbox failed ({status}): {text}");
        }
        let body: Value = resp.json().await?;
        Ok(serde_json::from_value(body["entries"].clone()).unwrap_or_default())
    }
}

/// Output produced by a harness adapter for one turn.
#[derive(Debug, Clone)]
pub struct TurnExecutionOutput {
    pub outcome: TurnOutcome,
    pub final_text: String,
    pub summary: Option<String>,
    pub harness_binding: Option<Value>,
    pub native_compacted: bool,
    pub declared_artifacts: Vec<AttachmentUpload>,
}

/// Control signals forwarded to a running harness execution from lease renewal.
#[derive(Debug, Clone)]
pub enum ExecutionControl {
    Steer(TurnSteerDirective),
    Cancel(Option<String>),
}

/// Context passed into a harness adapter when executing a claimed & dispatched turn.
pub struct TurnExecutionContext {
    pub worker_id: String,
    pub turn: ClaimedTurn,
    pub client: WorkerClient,
    pub controls: mpsc::Receiver<ExecutionControl>,
}

impl TurnExecutionContext {
    /// Returns true if this claimed turn is a manual or auto compaction turn (`turn_kind == "compact"`).
    pub fn is_compaction_turn(&self) -> bool {
        self.turn.turn_kind == "compact"
    }

    /// Optional `/compact` focus instructions from `input_snapshot.instructions`.
    pub fn compaction_instructions(&self) -> Option<&str> {
        self.turn
            .input_snapshot
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Extract the effective user prompt text from the pinned input snapshot.
    pub fn prompt_text(&self) -> String {
        self.turn
            .input_snapshot
            .get("payload")
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// Extract the requested model hint, if any.
    pub fn model_hint(&self) -> Option<String> {
        self.turn
            .input_snapshot
            .get("payload")
            .and_then(|p| p.get("model"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// Determines whether the worker MUST start a fresh native thread/session seeded from
    /// PostgreSQL portable history instead of resuming an existing native thread/session:
    /// 1. Harness / dedicated account changed (`last_harness != current_harness`).
    /// 2. Binding ownership differs (`bound_harness != current_harness` or `bound_worker_id != self.worker_id`).
    /// 3. Native thread is out of sync with `latest_compaction` (`synced_compaction_id != latest_compaction.id`).
    pub fn needs_portable_handoff(&self, current_harness: &str) -> bool {
        let has_prior_history = self.turn.latest_compaction.is_some()
            || self
                .turn
                .canonical_history
                .iter()
                .any(|m| m.turn_id != Some(self.turn.turn_id));
        if !has_prior_history {
            return false;
        }
        if self.turn.last_harness.as_deref() != Some(current_harness) {
            return true;
        }
        if let Some(bound_h) = self
            .turn
            .harness_binding
            .get("bound_harness")
            .and_then(Value::as_str)
            && bound_h != current_harness
        {
            return true;
        }
        if let Some(bound_w) = self
            .turn
            .harness_binding
            .get("bound_worker_id")
            .and_then(Value::as_str)
            && bound_w != self.worker_id
        {
            return true;
        }
        if let Some(comp) = &self.turn.latest_compaction {
            let expected = comp.id.to_string();
            if self
                .turn
                .harness_binding
                .get("synced_compaction_id")
                .and_then(Value::as_str)
                != Some(expected.as_str())
            {
                return true;
            }
        }
        false
    }

    /// Build a portable prompt carrying prior canonical state (latest compaction summary plus
    /// canonical messages strictly after `through_seq`) and any new snapshotted correspondence,
    /// without replaying native tool calls (`docs/harness-design.md` Section 5 & 6).
    pub fn build_portable_prompt(&self, include_history: bool) -> String {
        let mut parts = Vec::new();
        if include_history {
            let cutoff = self
                .turn
                .latest_compaction
                .as_ref()
                .map(|c| c.through_seq)
                .unwrap_or(0);
            if let Some(comp) = &self.turn.latest_compaction {
                parts.push(format!(
                    "Compacted conversation summary (through seq {}):\n{}",
                    comp.through_seq, comp.summary
                ));
            }
            let prior: Vec<&CanonicalMessage> = self
                .turn
                .canonical_history
                .iter()
                .filter(|m| m.turn_id != Some(self.turn.turn_id) && m.seq > cutoff)
                .collect();
            if !prior.is_empty() {
                let mut hist = String::from("Prior conversation history (portable handoff):\n");
                for msg in prior {
                    let harness_tag = msg
                        .harness
                        .as_deref()
                        .map(|h| format!(" [{h}]"))
                        .unwrap_or_default();
                    hist.push_str(&format!("- {}{}: {}\n", msg.role, harness_tag, msg.content));
                }
                parts.push(hist);
            }
        }
        if let Some(corrs) = self
            .turn
            .input_snapshot
            .get("correspondence")
            .and_then(Value::as_array)
            && !corrs.is_empty()
        {
            let mut mail_block = String::from("New mailbox correspondence since last turn:\n");
            for item in corrs {
                let from = item.get("from").and_then(Value::as_str).unwrap_or("unknown");
                let kind = item.get("kind").and_then(Value::as_str).unwrap_or("message");
                let text = item
                    .get("payload")
                    .and_then(|p| p.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                mail_block.push_str(&format!("- [{kind}] from {from}: {text}\n"));
            }
            parts.push(mail_block);
        }
        parts.push(self.prompt_text());
        parts.join("\n\n")
    }

    /// Build a standalone plaintext summarization prompt used to produce a portable compaction
    /// checkpoint in `fed_compactions` without relying on account-bound `encrypted_content`.
    pub fn build_compaction_prompt(&self) -> String {
        let cutoff = self
            .turn
            .latest_compaction
            .as_ref()
            .map(|c| c.through_seq)
            .unwrap_or(0);
        let through_seq = self
            .turn
            .input_snapshot
            .get("through_seq")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX);

        let mut parts = vec![
            "Summarize this conversation into a concise, self-contained plaintext handoff summary. \
             Preserve architectural decisions, file paths, code changes, open tasks, and explicit constraints."
                .to_owned(),
        ];
        if let Some(instr) = self.compaction_instructions() {
            parts.push(format!("Additional compaction instructions:\n{instr}"));
        }
        if let Some(comp) = &self.turn.latest_compaction {
            parts.push(format!(
                "Prior compacted summary (through seq {}):\n{}",
                comp.through_seq, comp.summary
            ));
        }
        let uncompacted: Vec<&CanonicalMessage> = self
            .turn
            .canonical_history
            .iter()
            .filter(|m| m.seq > cutoff && m.seq <= through_seq)
            .collect();
        if !uncompacted.is_empty() {
            let mut transcript = String::from("Uncompacted conversation turns:\n");
            for msg in uncompacted {
                let harness_tag = msg
                    .harness
                    .as_deref()
                    .map(|h| format!(" [{h}]"))
                    .unwrap_or_default();
                transcript.push_str(&format!("- {}{}: {}\n", msg.role, harness_tag, msg.content));
            }
            parts.push(transcript);
        }
        parts.join("\n\n")
    }

    /// Send a fenced durable checkpoint back to the Misakas server.
    pub async fn checkpoint(
        &self,
        kind: &str,
        payload: Value,
        harness_binding: Option<Value>,
    ) -> Result<()> {
        self.client
            .checkpoint(
                self.turn.attempt_id,
                &CheckpointRequest {
                    kind: kind.to_owned(),
                    payload,
                    harness_binding,
                },
            )
            .await?;
        Ok(())
    }
}

/// Trait implemented by every Misakas harness adapter (`misaka-codex`, `misaka-meka`, etc.).
pub trait HarnessAdapter: Send + Sync + 'static {
    fn harness_name(&self) -> &str;
    /// Only return `true` when this adapter genuinely supports steering an active native execution!
    fn supports_steer(&self) -> bool {
        false
    }
    fn execute_turn(
        &self,
        ctx: TurnExecutionContext,
    ) -> impl Future<Output = Result<TurnExecutionOutput>> + Send;
}

/// Generic worker loop executing the Misakas HTTP worker contract for any `HarnessAdapter`.
pub struct WorkerRunner<A: HarnessAdapter> {
    pub worker_id: String,
    pub client: WorkerClient,
    pub adapter: Arc<A>,
    pub lease_seconds: i64,
    pub renew_interval: Duration,
    pub poll_interval: Duration,
    pub conversation_filter: Option<Address>,
}

impl<A: HarnessAdapter> WorkerRunner<A> {
    pub fn new(worker_id: impl Into<String>, client: WorkerClient, adapter: A) -> Self {
        Self {
            worker_id: worker_id.into(),
            client,
            adapter: Arc::new(adapter),
            lease_seconds: 30,
            renew_interval: Duration::from_secs(5),
            poll_interval: Duration::from_millis(200),
            conversation_filter: None,
        }
    }

    /// Claim and execute at most ONE turn. Returns `Ok(Some(finish_response))` if a turn was
    /// claimed and finished, or `Ok(None)` if no matching queued turn was available.
    pub async fn run_once(&self) -> Result<Option<FinishTurnResponse>> {
        let claim_req = ClaimTurnRequest {
            worker_id: self.worker_id.clone(),
            harness: self.adapter.harness_name().to_owned(),
            supports_steer: self.adapter.supports_steer(),
            lease_seconds: self.lease_seconds,
            conversation_address: self.conversation_filter.clone(),
        };
        let Some(turn) = self.client.claim(&claim_req).await? else {
            return Ok(None);
        };
        let attempt_id = turn.attempt_id;

        // CRITICAL INVARIANT (Section 5): record dispatch BEFORE invoking the native harness!
        self.client.mark_dispatched(attempt_id).await?;

        let (ctrl_tx, ctrl_rx) = mpsc::channel(32);
        let renew_client = self.client.clone();
        let renew_interval = self.renew_interval;
        let lease_seconds = self.lease_seconds;
        let renew_task = tokio::spawn(async move {
            let mut cancel_sent = false;
            loop {
                tokio::time::sleep(renew_interval).await;
                match renew_client.renew(attempt_id, lease_seconds).await {
                    Ok(resp) => {
                        for steer in resp.steers {
                            if ctrl_tx.send(ExecutionControl::Steer(steer)).await.is_err() {
                                return;
                            }
                        }
                        if resp.cancel_requested && !cancel_sent {
                            cancel_sent = true;
                            let _ = ctrl_tx
                                .send(ExecutionControl::Cancel(resp.cancel_reason))
                                .await;
                        }
                    }
                    Err(_) => return,
                }
            }
        });

        let ctx = TurnExecutionContext {
            worker_id: self.worker_id.clone(),
            turn,
            client: self.client.clone(),
            controls: ctrl_rx,
        };
        let exec_result = self.adapter.execute_turn(ctx).await;
        renew_task.abort();

        let finish_req = match exec_result {
            Ok(out) => FinishTurnRequest {
                outcome: out.outcome,
                final_text: out.final_text,
                summary: out.summary,
                harness_binding: out.harness_binding,
                native_compacted: out.native_compacted,
                declared_artifacts: out.declared_artifacts,
            },
            Err(err) => FinishTurnRequest {
                outcome: TurnOutcome::Failed,
                final_text: format!("Harness adapter error: {err:#}"),
                summary: Some(format!("Adapter error: {err}")),
                harness_binding: None,
                native_compacted: false,
                declared_artifacts: vec![],
            },
        };

        let _ = self
            .client
            .checkpoint(
                attempt_id,
                &CheckpointRequest {
                    kind: "adapter_finalizing".into(),
                    payload: json!({ "outcome": finish_req.outcome }),
                    harness_binding: finish_req.harness_binding.clone(),
                },
            )
            .await;

        let finished = self.client.finish(attempt_id, &finish_req).await?;
        Ok(Some(finished))
    }

    /// Run the worker loop indefinitely until cancelled.
    pub async fn run_forever(&self) -> Result<()> {
        loop {
            match self.run_once().await {
                Ok(Some(_)) => {}
                Ok(None) => tokio::time::sleep(self.poll_interval).await,
                Err(err) => {
                    eprintln!("[{}] worker error: {err:#}", self.worker_id);
                    tokio::time::sleep(self.poll_interval).await;
                }
            }
        }
    }
}
