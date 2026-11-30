//! `misaka-meka` harness adapter (`docs/harness-design.md` Section 5).
//!
//! Translates the Meka HTTP service API (`meka serve`) into the exact same Misakas HTTP
//! worker contract as `misaka-codex`. Switches cleanly from Codex (or any other harness)
//! using PostgreSQL portable canonical history rather than replayed tool calls.

use crate::federation::types::TurnOutcome;
use crate::worker::{
    ExecutionControl, HarnessAdapter, TurnExecutionContext, TurnExecutionOutput,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::Duration;

/// Configuration for the `misaka-meka` adapter speaking Meka's `/v1/sessions` HTTP API.
#[derive(Debug, Clone)]
pub struct MekaWorkerAdapter {
    pub harness_name: String,
    /// Base URL of a running `meka serve` instance (e.g. `http://127.0.0.1:4100`).
    pub meka_url: String,
    pub bearer_token: Option<String>,
    pub profile: Option<String>,
    pub permission: String,
    pub working_directory: Option<String>,
    /// Meka's HTTP API queues inbox messages for subsequent turns rather than steering an
    /// active execution, so steering defaults truthfully to `false`.
    pub enable_steer: bool,
    http: reqwest::Client,
}

impl MekaWorkerAdapter {
    pub fn new(meka_url: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()?;
        Ok(Self {
            harness_name: std::env::var("MISAKAS_HARNESS_NAME").unwrap_or_else(|_| "meka".into()),
            meka_url: meka_url.into().trim_end_matches('/').to_owned(),
            bearer_token: std::env::var("MISAKAS_MEKA_TOKEN").ok(),
            profile: std::env::var("MISAKAS_MEKA_PROFILE").ok(),
            permission: std::env::var("MISAKAS_MEKA_PERMISSION")
                .unwrap_or_else(|_| "read".into()),
            working_directory: std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
            enable_steer: false,
            http,
        })
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(tok) = &self.bearer_token {
            req.bearer_auth(tok)
        } else {
            req
        }
    }

    async fn create_meka_session(&self) -> Result<String> {
        let mut body = json!({
            "permission": self.permission,
            "approvals": false,
        });
        if let Some(profile) = &self.profile {
            body["profile"] = json!(profile);
        }
        if let Some(wd) = &self.working_directory {
            body["working_directory"] = json!(wd);
        }
        let resp = self
            .auth(self.http.post(format!("{}/v1/sessions", self.meka_url)))
            .json(&body)
            .send()
            .await
            .context("POST /v1/sessions on Meka server")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Meka session creation failed ({status}): {text}");
        }
        let val: Value = resp.json().await?;
        val["id"]
            .as_str()
            .map(str::to_owned)
            .context("Meka session creation response missing `id`")
    }
}

impl MekaWorkerAdapter {
    fn extract_assistant_text(body: &Value) -> String {
        let mut assistant_parts = Vec::new();
        if let Some(messages) = body["messages"].as_array() {
            for msg in messages {
                if msg["role"].as_str() == Some("assistant")
                    && let Some(blocks) = msg["content"].as_array()
                {
                    for block in blocks {
                        if block["type"].as_str() == Some("text")
                            && let Some(t) = block["text"].as_str()
                        {
                            assistant_parts.push(t.to_owned());
                        }
                    }
                }
            }
        }
        if !assistant_parts.is_empty() {
            assistant_parts.join("\n")
        } else if let Some(refusal) = body["refusal_text"].as_str() {
            refusal.to_owned()
        } else if let Some(err) = body["error"]["message"].as_str() {
            err.to_owned()
        } else {
            String::new()
        }
    }

    async fn execute_compaction_turn(
        &self,
        ctx: &TurnExecutionContext,
    ) -> Result<TurnExecutionOutput> {
        if !ctx.needs_portable_handoff(&self.harness_name)
            && let Some(sid) = ctx
                .turn
                .harness_binding
                .get("meka_session_id")
                .and_then(Value::as_str)
        {
            let compact_url = format!("{}/v1/sessions/{sid}/compact", self.meka_url);
            let compact_body = json!({
                "instructions": ctx.compaction_instructions(),
                "keep_recent": false,
            });
            if let Ok(resp) = self
                .auth(self.http.post(&compact_url))
                .json(&compact_body)
                .send()
                .await
                && resp.status().is_success()
                && let Ok(val) = resp.json::<Value>().await
            {
                let summary_opt = val["summary"]
                    .as_str()
                    .or_else(|| val["item"]["summary"].as_str())
                    .or_else(|| val["compaction"]["summary"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(summary_text) = summary_opt {
                    let binding = json!({
                        "meka_session_id": sid,
                        "bound_harness": self.harness_name,
                        "bound_worker_id": ctx.worker_id,
                    });
                    return Ok(TurnExecutionOutput {
                        outcome: TurnOutcome::Completed,
                        final_text: summary_text,
                        summary: None,
                        harness_binding: Some(binding),
                        native_compacted: true,
                        declared_artifacts: vec![],
                    });
                }
            }
        }

        // Fallback: open a temporary Meka session (never saved) and generate a plaintext summary.
        let tmp_sid = self.create_meka_session().await?;
        let turn_url = format!("{}/v1/sessions/{tmp_sid}/turns", self.meka_url);
        let resp = self
            .auth(self.http.post(&turn_url))
            .json(&json!({
                "message": ctx.build_compaction_prompt(),
                "stream": false,
                "detach": false,
            }))
            .send()
            .await
            .context("POST /v1/sessions/{tmp}/turns on Meka server for compaction")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Ok(TurnExecutionOutput {
                outcome: TurnOutcome::Failed,
                final_text: format!("Meka compaction failed ({status}): {text}"),
                summary: Some(format!("Meka HTTP {status}")),
                harness_binding: None,
                native_compacted: false,
                declared_artifacts: vec![],
            });
        }

        let body: Value = resp.json().await?;
        let status = body["status"].as_str().unwrap_or("completed");
        let outcome = match status {
            "completed" | "finished" | "ok" => TurnOutcome::Completed,
            "canceled" | "cancelled" => TurnOutcome::Cancelled,
            _ => TurnOutcome::Failed,
        };
        Ok(TurnExecutionOutput {
            outcome,
            final_text: Self::extract_assistant_text(&body),
            summary: None,
            harness_binding: None,
            native_compacted: false,
            declared_artifacts: vec![],
        })
    }
}

impl HarnessAdapter for MekaWorkerAdapter {
    fn harness_name(&self) -> &str {
        &self.harness_name
    }

    fn supports_steer(&self) -> bool {
        self.enable_steer
    }

    async fn execute_turn(&self, mut ctx: TurnExecutionContext) -> Result<TurnExecutionOutput> {
        if ctx.is_compaction_turn() {
            return self.execute_compaction_turn(&ctx).await;
        }

        // 1. Reuse existing Meka session ONLY if harness/worker/compaction state match;
        //    otherwise open a fresh Meka session seeded with portable canonical history.
        let handoff = ctx.needs_portable_handoff(&self.harness_name);
        let existing_session = if !handoff {
            ctx.turn
                .harness_binding
                .get("meka_session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };

        let session_id = match existing_session {
            Some(id) => id,
            None => self.create_meka_session().await?,
        };
        let mut binding = json!({
            "meka_session_id": session_id,
            "bound_harness": self.harness_name,
            "bound_worker_id": ctx.worker_id,
        });
        if let Some(comp) = &ctx.turn.latest_compaction {
            binding["synced_compaction_id"] = json!(comp.id.to_string());
        }

        ctx.checkpoint(
            "harness_bound",
            json!({
                "harness": self.harness_name,
                "worker_id": ctx.worker_id,
                "session_id": session_id,
                "portable_handoff": handoff,
            }),
            Some(binding.clone()),
        )
        .await?;

        // 2. Submit turn to Meka HTTP API (`POST /v1/sessions/{id}/turns`).
        let prompt_text = ctx.build_portable_prompt(handoff);
        let turn_url = format!("{}/v1/sessions/{session_id}/turns", self.meka_url);
        let cancel_url = format!("{}/v1/sessions/{session_id}/cancel", self.meka_url);
        let turn_body = json!({
            "message": prompt_text,
            "stream": false,
            "detach": false,
        });

        let req_fut = self.auth(self.http.post(&turn_url)).json(&turn_body).send();
        tokio::pin!(req_fut);

        let mut cancelled = false;
        let response = loop {
            tokio::select! {
                res = &mut req_fut => break res.context("POST /v1/sessions/{id}/turns on Meka")?,
                ctrl = ctx.controls.recv() => {
                    if let Some(ExecutionControl::Cancel(reason)) = ctrl {
                        cancelled = true;
                        let _ = self.auth(self.http.post(&cancel_url)).send().await;
                        let _ = ctx.checkpoint(
                            "cancel_forwarded",
                            json!({ "reason": reason }),
                            None,
                        ).await;
                    }
                }
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Ok(TurnExecutionOutput {
                outcome: if cancelled {
                    TurnOutcome::Cancelled
                } else {
                    TurnOutcome::Failed
                },
                final_text: format!("Meka turn failed ({status}): {text}"),
                summary: Some(format!("Meka HTTP {status}")),
                harness_binding: Some(binding),
                native_compacted: false,
                declared_artifacts: vec![],
            });
        }

        let body: Value = response.json().await?;
        let status = body["status"].as_str().unwrap_or("completed");
        let outcome = match status {
            "completed" | "finished" | "ok" => TurnOutcome::Completed,
            "canceled" | "cancelled" => TurnOutcome::Cancelled,
            "failed" | "error" => TurnOutcome::Failed,
            _ if cancelled => TurnOutcome::Cancelled,
            _ => TurnOutcome::Completed,
        };

        Ok(TurnExecutionOutput {
            outcome,
            final_text: Self::extract_assistant_text(&body),
            summary: None,
            harness_binding: Some(binding),
            native_compacted: false,
            declared_artifacts: vec![],
        })
    }
}
