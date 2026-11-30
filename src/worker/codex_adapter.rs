//! `misaka-codex` harness adapter (`docs/harness-design.md` Section 5).
//!
//! Translates the Codex app-server stdio JSON-RPC protocol (`codex app-server --listen stdio://`)
//! into the Misakas HTTP worker contract. Switches cleanly from other harnesses using PostgreSQL
//! portable canonical history rather than replayed tool calls.

use crate::federation::types::TurnOutcome;
use crate::worker::{
    ExecutionControl, HarnessAdapter, TurnExecutionContext, TurnExecutionOutput,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};

const CODEX_SETUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for the `misaka-codex` adapter.
#[derive(Debug, Clone)]
pub struct CodexWorkerAdapter {
    pub harness_name: String,
    pub codex_bin: String,
    pub working_dir: PathBuf,
    pub sandbox: String,
    pub approval_policy: String,
    pub enable_steer: bool,
}

impl Default for CodexWorkerAdapter {
    fn default() -> Self {
        Self {
            harness_name: std::env::var("MISAKAS_HARNESS_NAME").unwrap_or_else(|_| "codex".into()),
            codex_bin: std::env::var("MISAKAS_CODEX_BIN").unwrap_or_else(|_| "codex".into()),
            working_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            sandbox: "read-only".into(),
            approval_policy: "never".into(),
            enable_steer: true,
        }
    }
}

struct CodexWire {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    buf: Vec<u8>,
}

impl CodexWire {
    async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        tokio::time::timeout(CODEX_SETUP_TIMEOUT, async {
            self.stdin.write_all(&bytes).await?;
            self.stdin.flush().await
        })
        .await
        .context("Codex stdio write timed out")??;
        Ok(())
    }

    async fn read(&mut self) -> Result<Value> {
        const FRAME_LIMIT: usize = 64 * 1024 * 1024;
        loop {
            let chunk = self.stdout.fill_buf().await?;
            anyhow::ensure!(!chunk.is_empty(), "Codex app-server disconnected");
            let end = chunk.iter().position(|&b| b == b'\n');
            let len = end.unwrap_or(chunk.len());
            anyhow::ensure!(
                len <= FRAME_LIMIT - self.buf.len(),
                "Codex JSON-RPC frame exceeds 64 MiB"
            );
            self.buf.extend_from_slice(&chunk[..len]);
            self.stdout.consume(len + usize::from(end.is_some()));
            if end.is_some() {
                let msg = serde_json::from_slice(&self.buf)?;
                self.buf.clear();
                return Ok(msg);
            }
        }
    }

    async fn rpc(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.send(json!({ "id": id, "method": method, "params": params }))
            .await?;
        loop {
            let msg = self.read().await?;
            if msg.get("method").is_some() {
                if msg.get("id").is_some() {
                    let _ = self
                        .send(json!({
                            "id": msg["id"],
                            "error": { "code": -32601, "message": "Unsupported client request" }
                        }))
                        .await;
                }
            } else if msg["id"] == id {
                if let Some(err) = msg.get("error") {
                    bail!("{method}: {}", err["message"]);
                }
                return Ok(msg["result"].clone());
            }
        }
    }
}

impl CodexWorkerAdapter {
    async fn execute_compaction_turn(
        &self,
        ctx: &mut TurnExecutionContext,
        wire: &mut CodexWire,
    ) -> Result<TurnExecutionOutput> {
        // Option B compaction:
        // 1. If we own a resumable native Codex thread, invoke `thread/compact/start` on it so
        //    staying on this Codex account continues with OpenAI's original `encrypted_content`.
        // 2. Also run a disposable summarization thread (`tmp_tid`, never saved) to generate a
        //    portable plaintext summary stored in `fed_compactions` for cross-account/harness handoffs.
        let can_resume = !ctx.needs_portable_handoff(&self.harness_name);
        let existing_thread = if can_resume {
            ctx.turn
                .harness_binding
                .get("codex_thread_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };

        let mut native_compacted = false;
        let mut preserved_tid: Option<String> = None;

        if let Some(tid) = existing_thread {
            let resume_opts = json!({
                "threadId": tid,
                "cwd": self.working_dir,
                "sandbox": self.sandbox,
                "approvalPolicy": self.approval_policy,
            });
            if wire.rpc(2, "thread/resume", resume_opts).await.is_ok()
                && wire
                    .rpc(3, "thread/compact/start", json!({ "threadId": tid }))
                    .await
                    .is_ok()
            {
                let mut saw_turn_started = false;
                let wait_res = tokio::time::timeout(Duration::from_secs(120), async {
                    loop {
                        let msg = wire.read().await?;
                        let Some(method) = msg["method"].as_str() else {
                            continue;
                        };
                        if msg.get("id").is_some() {
                            let _ = wire
                                .send(json!({
                                    "id": msg["id"],
                                    "error": { "code": -32601, "message": "Unsupported client request" }
                                }))
                                .await;
                            continue;
                        }
                        let params = &msg["params"];
                        if params["threadId"].as_str().is_some_and(|t| t != tid) {
                            continue;
                        }
                        match method {
                            "turn/started" => {
                                saw_turn_started = true;
                            }
                            "turn/completed" => {
                                let status = params["turn"]["status"]
                                    .as_str()
                                    .unwrap_or("completed");
                                anyhow::ensure!(
                                    status != "failed" && status != "interrupted" && status != "cancelled",
                                    "Native thread compaction ended with status {status}"
                                );
                                return anyhow::Ok(());
                            }
                            "thread/compacted" if !saw_turn_started => {
                                return anyhow::Ok(());
                            }
                            _ => {}
                        }
                    }
                })
                .await;

                if matches!(wait_res, Ok(Ok(()))) {
                    native_compacted = true;
                    preserved_tid = Some(tid.clone());
                    let _ = ctx
                        .checkpoint(
                            "native_compaction_completed",
                            json!({ "harness": self.harness_name, "thread_id": tid }),
                            None,
                        )
                        .await;
                }
            }
        }

        // Disposable summarization thread so we never pollute the resumed native thread with a
        // meta-prompt yet still persist a portable plaintext summary in PostgreSQL.
        let tmp_thread = wire
            .rpc(
                10,
                "thread/start",
                json!({
                    "cwd": self.working_dir,
                    "sandbox": "read-only",
                    "approvalPolicy": "never",
                }),
            )
            .await?;
        let tmp_tid = tmp_thread["thread"]["id"]
            .as_str()
            .context("Missing temporary Codex thread id for compaction summary")?
            .to_owned();

        let prompt_text = ctx.build_compaction_prompt();
        let mut turn_params = json!({
            "threadId": tmp_tid,
            "input": [{ "type": "text", "text": prompt_text }],
        });
        if let Some(model) = ctx.model_hint() {
            turn_params["model"] = json!(model);
        }

        wire.send(json!({
            "id": 11u64,
            "method": "turn/start",
            "params": turn_params,
        }))
        .await?;

        let mut summary_text = String::new();
        let outcome;
        loop {
            let msg = wire.read().await?;
            if let Some(method) = msg["method"].as_str() {
                if msg.get("id").is_some() {
                    let _ = wire
                        .send(json!({
                            "id": msg["id"],
                            "error": { "code": -32601, "message": "Unsupported client request" }
                        }))
                        .await;
                    continue;
                }
                let params = &msg["params"];
                if params["threadId"].as_str().is_some_and(|t| t != tmp_tid) {
                    continue;
                }
                match method {
                    "item/agentMessage/delta" => {
                        if let Some(delta) = params["delta"].as_str() {
                            summary_text.push_str(delta);
                        }
                    }
                    "item/completed" => {
                        let item = &params["item"];
                        if item["type"] == "agentMessage"
                            && let Some(text) = item["text"].as_str()
                        {
                            summary_text = text.to_owned();
                        }
                    }
                    "turn/completed" => {
                        let status = params["turn"]["status"]
                            .as_str()
                            .unwrap_or("completed");
                        outcome = match status {
                            "failed" => TurnOutcome::Failed,
                            "interrupted" | "cancelled" => TurnOutcome::Cancelled,
                            _ => TurnOutcome::Completed,
                        };
                        break;
                    }
                    _ => {}
                }
            } else if msg["id"] == 11 {
                if let Some(err) = msg.get("error") {
                    summary_text = err["message"]
                        .as_str()
                        .unwrap_or("Codex rejected compaction turn/start")
                        .to_owned();
                    outcome = TurnOutcome::Failed;
                    break;
                }
            }
        }

        let binding = preserved_tid.map(|tid| {
            json!({
                "codex_thread_id": tid,
                "bound_harness": self.harness_name,
                "bound_worker_id": ctx.worker_id,
            })
        });

        Ok(TurnExecutionOutput {
            outcome,
            final_text: summary_text,
            summary: None,
            harness_binding: binding,
            native_compacted,
            declared_artifacts: vec![],
        })
    }
}

impl HarnessAdapter for CodexWorkerAdapter {
    fn harness_name(&self) -> &str {
        &self.harness_name
    }

    fn supports_steer(&self) -> bool {
        self.enable_steer
    }

    async fn execute_turn(&self, mut ctx: TurnExecutionContext) -> Result<TurnExecutionOutput> {
        let mut child = Command::new(&self.codex_bin)
            .args(["app-server", "--listen", "stdio://"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Launching {} app-server", self.codex_bin))?;

        let mut wire = CodexWire {
            stdin: child.stdin.take().context("missing codex stdin")?,
            stdout: BufReader::new(child.stdout.take().context("missing codex stdout")?),
            buf: Vec::new(),
        };

        // 1. Handshake
        tokio::time::timeout(CODEX_SETUP_TIMEOUT, async {
            wire.rpc(
                1,
                "initialize",
                json!({ "clientInfo": { "name": "misaka-codex", "version": env!("CARGO_PKG_VERSION") } }),
            )
            .await?;
            wire.send(json!({ "method": "initialized" })).await?;
            anyhow::Ok(())
        })
        .await
        .context("Codex handshake timed out")??;

        if ctx.is_compaction_turn() {
            return self.execute_compaction_turn(&mut ctx, &mut wire).await;
        }

        // 2. Resume existing Codex thread ONLY if harness/account, worker ownership, and
        //    compaction state all match AND `thread/resume` succeeds; otherwise start a fresh
        //    thread seeded with `[latest compaction summary] + [post-compaction canonical history]`.
        let mut handoff = ctx.needs_portable_handoff(&self.harness_name);
        let existing_thread = if !handoff {
            ctx.turn
                .harness_binding
                .get("codex_thread_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };

        let mut thread_opts = json!({
            "cwd": self.working_dir,
            "sandbox": self.sandbox,
            "approvalPolicy": self.approval_policy,
        });
        let thread_result = if let Some(tid) = existing_thread {
            thread_opts["threadId"] = json!(tid);
            match wire.rpc(2, "thread/resume", thread_opts.clone()).await {
                Ok(res) => res,
                Err(_) => {
                    // Fallback thread no longer has prior context: seed portable compacted history.
                    handoff = true;
                    thread_opts.as_object_mut().unwrap().remove("threadId");
                    wire.rpc(2, "thread/start", thread_opts).await?
                }
            }
        } else {
            wire.rpc(2, "thread/start", thread_opts).await?
        };

        let thread_id = thread_result["thread"]["id"]
            .as_str()
            .context("Missing Codex thread id")?
            .to_owned();
        let mut binding = json!({
            "codex_thread_id": thread_id,
            "bound_harness": self.harness_name,
            "bound_worker_id": ctx.worker_id,
        });
        if let Some(comp) = &ctx.turn.latest_compaction {
            binding["synced_compaction_id"] = json!(comp.id.to_string());
        }

        // Persist binding immediately via fenced checkpoint.
        ctx.checkpoint(
            "harness_bound",
            json!({
                "harness": self.harness_name,
                "worker_id": ctx.worker_id,
                "thread_id": thread_id,
                "portable_handoff": handoff,
            }),
            Some(binding.clone()),
        )
        .await?;

        // 3. Start native turn
        let prompt_text = ctx.build_portable_prompt(handoff);
        let mut turn_params = json!({
            "threadId": thread_id,
            "input": [{ "type": "text", "text": prompt_text }],
        });
        if let Some(model) = ctx.model_hint() {
            turn_params["model"] = json!(model);
        }

        let mut rpc_id = 10u64;
        wire.send(json!({
            "id": rpc_id,
            "method": "turn/start",
            "params": turn_params,
        }))
        .await?;

        let mut native_turn_id: Option<String> = None;
        let mut accumulated_text = String::new();
        let outcome;

        loop {
            tokio::select! {
                ctrl = ctx.controls.recv() => {
                    match ctrl {
                        Some(ExecutionControl::Steer(steer)) => {
                            if let Some(tid) = native_turn_id.as_deref() {
                                rpc_id += 1;
                                let _ = wire.send(json!({
                                    "id": rpc_id,
                                    "method": "turn/steer",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": tid,
                                        "input": [{ "type": "text", "text": steer.instruction }],
                                    }
                                })).await;
                                let _ = ctx.checkpoint(
                                    "turn_steered",
                                    json!({ "steer_id": steer.id, "instruction": steer.instruction }),
                                    None,
                                ).await;
                            }
                        }
                        Some(ExecutionControl::Cancel(reason)) => {
                            rpc_id += 1;
                            let _ = wire.send(json!({
                                "id": rpc_id,
                                "method": "turn/interrupt",
                                "params": { "threadId": thread_id }
                            })).await;
                            let _ = ctx.checkpoint(
                                "cancel_forwarded",
                                json!({ "reason": reason }),
                                None,
                            ).await;
                        }
                        None => {}
                    }
                }
                incoming = wire.read() => {
                    let msg = incoming?;
                    if let Some(method) = msg["method"].as_str() {
                        if msg.get("id").is_some() {
                            let _ = wire.send(json!({
                                "id": msg["id"],
                                "error": { "code": -32601, "message": "Unsupported client request" }
                            })).await;
                            continue;
                        }
                        let params = &msg["params"];
                        if params["threadId"].as_str().is_some_and(|t| t != thread_id) {
                            continue;
                        }
                        match method {
                            "turn/started" => {
                                native_turn_id = params["turn"]["id"]
                                    .as_str()
                                    .or_else(|| params["turnId"].as_str())
                                    .map(str::to_owned);
                                let _ = ctx.checkpoint(
                                    "native_turn_started",
                                    json!({ "native_turn_id": native_turn_id }),
                                    None,
                                ).await;
                            }
                            "item/agentMessage/delta" => {
                                if let Some(delta) = params["delta"].as_str() {
                                    accumulated_text.push_str(delta);
                                }
                            }
                            "item/completed" => {
                                let item = &params["item"];
                                if item["type"] == "agentMessage"
                                    && let Some(text) = item["text"].as_str()
                                {
                                    accumulated_text = text.to_owned();
                                    let _ = ctx.checkpoint(
                                        "message_checkpoint",
                                        json!({ "text": accumulated_text }),
                                        None,
                                    ).await;
                                }
                            }
                            "turn/completed" => {
                                let status = params["turn"]["status"].as_str().unwrap_or("completed");
                                outcome = match status {
                                    "failed" => {
                                        if accumulated_text.is_empty() {
                                            accumulated_text = params["turn"]["error"]["message"]
                                                .as_str()
                                                .unwrap_or("Codex turn failed")
                                                .to_owned();
                                        }
                                        TurnOutcome::Failed
                                    }
                                    "interrupted" | "cancelled" => TurnOutcome::Cancelled,
                                    _ => TurnOutcome::Completed,
                                };
                                break;
                            }
                            _ => {}
                        }
                    } else if msg["id"] == 10 {
                        if let Some(err) = msg.get("error") {
                            accumulated_text = err["message"]
                                .as_str()
                                .unwrap_or("Codex rejected turn/start")
                                .to_owned();
                            outcome = TurnOutcome::Failed;
                            break;
                        }
                    }
                }
            }
        }

        Ok(TurnExecutionOutput {
            outcome,
            final_text: accumulated_text,
            summary: None,
            harness_binding: Some(binding),
            native_compacted: false,
            declared_artifacts: vec![],
        })
    }
}
