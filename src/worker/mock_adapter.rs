//! Deterministic programmable harness adapter for testing all federation invariants
//! (Milestones 1, 2, and 3 in `docs/harness-design.md` Section 7).

use crate::federation::types::{AttachmentUpload, TurnOutcome};
use crate::worker::{
    ExecutionControl, HarnessAdapter, TurnExecutionContext, TurnExecutionOutput,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct RecordedExecution {
    pub turn_id: Uuid,
    pub attempt_id: Uuid,
    pub harness: String,
    pub conversation_address: String,
    pub prompt: String,
    pub portable_handoff: bool,
    pub is_compaction: bool,
    pub native_compacted: bool,
    pub received_steers: Vec<String>,
    pub cancel_requested: bool,
    pub canonical_history_len: usize,
}

type ResponseFn = Arc<dyn Fn(&TurnExecutionContext, &[String]) -> (String, Vec<AttachmentUpload>) + Send + Sync>;

/// Configurable harness adapter that speaks the real Misakas HTTP worker contract.
#[derive(Clone)]
pub struct ProgrammableAdapter {
    pub name: String,
    pub steer_capable: bool,
    pub delay: Duration,
    pub records: Arc<Mutex<Vec<RecordedExecution>>>,
    response_fn: ResponseFn,
}

impl ProgrammableAdapter {
    pub fn new(name: impl Into<String>, steer_capable: bool) -> Self {
        let name_str = name.into();
        let label = name_str.clone();
        Self {
            name: name_str,
            steer_capable,
            delay: Duration::from_millis(10),
            records: Arc::new(Mutex::new(Vec::new())),
            response_fn: Arc::new(move |ctx, steers| {
                let handoff = ctx.needs_portable_handoff(&label);
                let prompt = ctx.build_portable_prompt(handoff);
                let mut answer = format!("[{label}] answered: {prompt}");
                if !steers.is_empty() {
                    answer.push_str(&format!(" | steered: {}", steers.join("; ")));
                }
                (answer, vec![])
            }),
        }
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn with_responder<F>(mut self, f: F) -> Self
    where
        F: Fn(&TurnExecutionContext, &[String]) -> (String, Vec<AttachmentUpload>) + Send + Sync + 'static,
    {
        self.response_fn = Arc::new(f);
        self
    }

    pub fn recorded(&self) -> Vec<RecordedExecution> {
        self.records.lock().unwrap().clone()
    }
}

impl HarnessAdapter for ProgrammableAdapter {
    fn harness_name(&self) -> &str {
        &self.name
    }

    fn supports_steer(&self) -> bool {
        self.steer_capable
    }

    async fn execute_turn(&self, mut ctx: TurnExecutionContext) -> Result<TurnExecutionOutput> {
        let is_compaction = ctx.is_compaction_turn();
        let handoff = ctx.needs_portable_handoff(&self.name);
        let binding_key = format!("{}_thread_id", self.name);

        if is_compaction {
            let prompt = ctx.build_compaction_prompt();
            let existing_tid = if !handoff {
                ctx.turn
                    .harness_binding
                    .get(&binding_key)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            };
            let native_compacted = existing_tid.is_some();
            let summary = format!(
                "[compacted-summary:{}] through_seq={}",
                self.name,
                ctx.turn
                    .input_snapshot
                    .get("through_seq")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
            );
            let binding = existing_tid.map(|tid| {
                json!({
                    binding_key: tid,
                    "bound_harness": self.name,
                    "bound_worker_id": ctx.worker_id,
                })
            });
            self.records.lock().unwrap().push(RecordedExecution {
                turn_id: ctx.turn.turn_id,
                attempt_id: ctx.turn.attempt_id,
                harness: self.name.clone(),
                conversation_address: ctx.turn.conversation_address.as_canonical(),
                prompt,
                portable_handoff: handoff,
                is_compaction: true,
                native_compacted,
                received_steers: vec![],
                cancel_requested: false,
                canonical_history_len: ctx.turn.canonical_history.len(),
            });
            return Ok(TurnExecutionOutput {
                outcome: TurnOutcome::Completed,
                final_text: summary,
                summary: None,
                harness_binding: binding,
                native_compacted,
                declared_artifacts: vec![],
            });
        }

        let full_prompt = ctx.build_portable_prompt(handoff);
        let native_id = if !handoff {
            ctx.turn
                .harness_binding
                .get(&binding_key)
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        }
        .unwrap_or_else(|| format!("{}-{}", self.name, Uuid::new_v4()));
        let mut binding = json!({
            binding_key: native_id,
            "bound_harness": self.name,
            "bound_worker_id": ctx.worker_id,
        });
        if let Some(comp) = &ctx.turn.latest_compaction {
            binding["synced_compaction_id"] = json!(comp.id.to_string());
        }

        ctx.checkpoint(
            "harness_started",
            json!({ "harness": self.name, "portable_handoff": handoff }),
            Some(binding.clone()),
        )
        .await?;

        let mut steers = Vec::new();
        let mut cancel_requested = false;

        let deadline = tokio::time::Instant::now() + self.delay;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                ctrl = ctx.controls.recv() => {
                    match ctrl {
                        Some(ExecutionControl::Steer(s)) => {
                            steers.push(s.instruction.clone());
                            let _ = ctx.checkpoint(
                                "turn_steered",
                                json!({ "steer_id": s.id, "instruction": s.instruction }),
                                None,
                            ).await;
                        }
                        Some(ExecutionControl::Cancel(reason)) => {
                            cancel_requested = true;
                            let _ = ctx.checkpoint(
                                "turn_cancel_observed",
                                json!({ "reason": reason }),
                                None,
                            ).await;
                            break;
                        }
                        None => break,
                    }
                }
            }
        }

        let (final_text, declared_artifacts) = (self.response_fn)(&ctx, &steers);

        self.records.lock().unwrap().push(RecordedExecution {
            turn_id: ctx.turn.turn_id,
            attempt_id: ctx.turn.attempt_id,
            harness: self.name.clone(),
            conversation_address: ctx.turn.conversation_address.as_canonical(),
            prompt: full_prompt,
            portable_handoff: handoff,
            is_compaction: false,
            native_compacted: false,
            received_steers: steers,
            cancel_requested,
            canonical_history_len: ctx.turn.canonical_history.len(),
        });

        Ok(TurnExecutionOutput {
            outcome: if cancel_requested {
                TurnOutcome::Cancelled
            } else {
                TurnOutcome::Completed
            },
            final_text,
            summary: None,
            harness_binding: Some(binding),
            native_compacted: false,
            declared_artifacts,
        })
    }
}
