use crate::chat::*;
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{path::PathBuf, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout, Command},
    sync::{mpsc, watch},
};

pub struct Codex {
    pub state_dir: PathBuf,
}

struct Wire {
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Wire {
    async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.input.write_all(&bytes).await?;
        self.input.flush().await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<Value> {
        let line = self
            .lines
            .next_line()
            .await?
            .context("Codex app server disconnected")?;
        Ok(serde_json::from_str(&line)?)
    }

    async fn unsupported(&mut self, message: &Value) -> Result<()> {
        self.send(json!({"id":message["id"],"error":{"code":-32601,"message":"Unsupported client request"}})).await
    }

    async fn setup_request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.send(json!({ "id":id, "method":method, "params":params }))
            .await?;
        loop {
            let reply = self.read().await?;
            if reply.get("method").is_some() {
                if reply.get("id").is_some() {
                    self.unsupported(&reply).await?;
                }
            } else if reply["id"] == id {
                if let Some(error) = reply.get("error") {
                    bail!("{method}: {}", error["message"]);
                }
                return Ok(reply["result"].clone());
            }
        }
    }
}

fn chat_item(item: &Value, turn: &str, order: usize) -> Option<Message> {
    let mut image = None;
    let (role, text) = match item["type"].as_str()? {
        "agentMessage" => ("assistant", item["text"].as_str()?.to_owned()),
        "imageGeneration" if item["failure"].is_null() && item["status"] != "failed" => {
            let path = item["savedPath"]
                .as_str()
                .filter(|p| !p.is_empty())
                .map(PathBuf::from);
            let bytes = item["result"].as_str().and_then(|result| {
                let data = result
                    .split_once(";base64,")
                    .map_or(result, |(_, data)| data);
                if data.is_empty() {
                    return None;
                }
                STANDARD.decode(data).ok().map(Into::into)
            });
            if path.is_none() && bytes.is_none() {
                return None;
            }
            image = Some(GeneratedImage { path, bytes });
            ("image", "Generated image".to_owned())
        }
        "userMessage" => (
            "user",
            item["content"]
                .as_array()?
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => return None,
    };
    Some(Message {
        order,
        turn: turn.into(),
        role,
        text,
        id: item["id"].as_str().map(str::to_owned),
        image,
    })
}

fn tool_fields(item: &Value, fields: &[&str]) -> String {
    let values: serde_json::Map<_, _> = fields
        .iter()
        .filter_map(|&key| {
            item.get(key)
                .filter(|value| !value.is_null())
                .map(|v| (key.to_owned(), v.clone()))
        })
        .collect();
    if values.is_empty() {
        return String::new();
    }
    if values.len() == 1 {
        let value = values.values().next().unwrap();
        return value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| serde_json::to_string_pretty(value).unwrap());
    }
    serde_json::to_string_pretty(&values).unwrap()
}

fn account_limits(snapshot: &Value) -> Vec<LimitWindow> {
    ["primary", "secondary"]
        .iter()
        .filter_map(|key| {
            let window = &snapshot[*key];
            Some(LimitWindow {
                used_percent: window["usedPercent"].as_u64()?,
                minutes: window["windowDurationMins"].as_u64(),
                resets_at: window["resetsAt"].as_i64(),
            })
        })
        .collect()
}

fn update(state: &mut Conversation, method: &str, p: &Value) {
    let turn = p["turnId"]
        .as_str()
        .or_else(|| p["turn"]["id"].as_str())
        .unwrap_or_default();
    let order = state.messages.len() + state.activities.len();
    if let Some(started_at) = p["turn"]["startedAt"].as_i64() {
        state.turn_started_at.insert(turn.to_owned(), started_at);
    }
    match method {
        "thread/tokenUsage/updated" => {
            let usage = &p["tokenUsage"];
            if let Some(used_tokens) = usage["last"]["totalTokens"].as_u64() {
                state.context = Some(ContextUsage {
                    used_tokens,
                    window_tokens: usage["modelContextWindow"].as_u64().filter(|&n| n > 0),
                });
            }
        }
        "turn/started" => state.status = Status::Working,
        "turn/completed" => {
            state.status = Status::Ready;
            if p["turn"]["status"] == "failed" {
                state.messages.push(Message {
                    order,
                    turn: turn.into(),
                    role: "error",
                    id: None,
                    image: None,
                    text: p["turn"]["error"]["message"]
                        .as_str()
                        .unwrap_or("Turn failed")
                        .to_owned(),
                });
            }
        }
        "item/agentMessage/delta" => {
            let (Some(id), Some(delta)) = (p["itemId"].as_str(), p["delta"].as_str()) else {
                return;
            };
            if let Some(msg) = state
                .messages
                .iter_mut()
                .rev()
                .find(|m| m.id.as_deref() == Some(id))
            {
                msg.text.push_str(delta);
            } else {
                state.messages.push(Message {
                    order,
                    turn: turn.into(),
                    role: "assistant",
                    id: Some(id.into()),
                    image: None,
                    text: delta.into(),
                });
            }
        }
        "item/started" | "item/completed" => {
            let item = &p["item"];
            if let Some(kind) = item["type"].as_str().filter(|kind| {
                matches!(
                    *kind,
                    "commandExecution"
                        | "mcpToolCall"
                        | "dynamicToolCall"
                        | "fileChange"
                        | "webSearch"
                        | "imageView"
                        | "imageGeneration"
                        | "collabAgentToolCall"
                )
            }) {
                let id = item["id"].as_str().unwrap_or_default();
                let status = item["status"]
                    .as_str()
                    .unwrap_or(if method == "item/started" {
                        "inProgress"
                    } else {
                        "completed"
                    });
                let title = match kind {
                    "commandExecution" => "Command",
                    "fileChange" => "File change",
                    "webSearch" => "Web search",
                    "imageView" => "View image",
                    "imageGeneration" => "Generate image",
                    "collabAgentToolCall" => "Agent call",
                    _ => item["tool"].as_str().unwrap_or("Tool call"),
                };
                let (input_fields, output_fields): (&[&str], &[&str]) = match kind {
                    "commandExecution" => (&["command"], &["aggregatedOutput"]),
                    "mcpToolCall" => (&["arguments"], &["result", "error"]),
                    "dynamicToolCall" => (&["arguments"], &["contentItems"]),
                    "fileChange" => (&["changes"], &[]),
                    "webSearch" => (&["query", "action"], &["results"]),
                    "imageView" => (&["path"], &[]),
                    "imageGeneration" => {
                        (&["revisedPrompt", "inputImages"], &["savedPath", "failure"])
                    }
                    _ => (&["prompt", "receiverThreadIds", "model"], &["agentsStates"]),
                };
                let mut activity = Activity {
                    order,
                    id: id.into(),
                    turn: turn.into(),
                    title: title.into(),
                    input: tool_fields(item, input_fields),
                    output: tool_fields(item, output_fields),
                    status: status.into(),
                };
                if let Some(old) = state.activities.iter_mut().find(|a| a.id == id) {
                    activity.order = old.order;
                    *old = activity;
                } else {
                    state.activities.push(activity);
                }
            }
            if method == "item/started" && item["type"] != "userMessage" {
                return;
            }
            if let Some(mut msg) = chat_item(&p["item"], turn, order) {
                if let Some(old) = state.messages.iter_mut().rev().find(|m| m.id == msg.id) {
                    msg.order = old.order;
                    *old = msg;
                } else {
                    state.messages.push(msg);
                }
            }
        }
        _ => {}
    }
}

impl ChatAdapter for Codex {
    fn name(&self) -> &'static str {
        "Codex"
    }

    async fn run(
        self,
        mut prompts: mpsc::Receiver<Prompt>,
        view: watch::Sender<Conversation>,
    ) -> Result<()> {
        let mut child = Command::new("codex")
            .args(["app-server", "--listen", "stdio://"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Launching codex app-server")?;
        let mut wire = Wire {
            input: child.stdin.take().unwrap(),
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
        };
        wire.setup_request(
            1,
            "initialize",
            json!({"clientInfo":{"name":"misakas","version":"0.1.0"}}),
        )
        .await?;
        wire.send(json!({"method":"initialized"})).await?;
        tokio::fs::create_dir_all(&self.state_dir).await?;
        let session_path = self.state_dir.join("codex-thread");
        let mut options =
            json!({"cwd":std::env::current_dir()?,"sandbox":"read-only","approvalPolicy":"never"});
        let method = match tokio::fs::read_to_string(&session_path).await {
            Ok(id) => {
                options["threadId"] = json!(id.trim());
                "thread/resume"
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match tokio::fs::read(self.state_dir.join("branch.json")).await {
                    Ok(bytes) => {
                        #[derive(serde::Deserialize)]
                        struct Branch {
                            source: PathBuf,
                            through: String,
                        }
                        let branch: Branch = serde_json::from_slice(&bytes)?;
                        let parent =
                            tokio::fs::read_to_string(branch.source.join("codex-thread")).await?;
                        options["threadId"] = json!(parent.trim());
                        options["lastTurnId"] = json!(branch.through);
                        "thread/fork"
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => "thread/start",
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        };
        let mut models = Vec::new();
        let mut cursor = Value::Null;
        loop {
            let page = wire
                .setup_request(3, "model/list", json!({"cursor":cursor}))
                .await?;
            if let Some(entries) = page["data"].as_array() {
                models.extend(entries.iter().filter_map(|entry| {
                    Some(Model {
                        id: entry["model"].as_str()?.into(),
                        name: entry["displayName"].as_str()?.into(),
                    })
                }));
            }
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        let result = wire.setup_request(2, method, options).await?;
        let thread = result["thread"]["id"]
            .as_str()
            .context("Missing Codex thread id")?;
        view.send_modify(|state| {
            state.models = models;
            state.model = result["model"].as_str().unwrap_or_default().into();
            if let Some(turns) = result["thread"]["turns"].as_array() {
                for turn in turns {
                    if let Some(items) = turn["items"].as_array() {
                        for item in items {
                            update(
                                state,
                                "item/completed",
                                &json!({"turnId":turn["id"],"item":item}),
                            );
                        }
                        update(state, "turn/completed", &json!({"turn":turn}));
                    }
                }
            }
            state.status = Status::Ready;
        });
        const LIMITS_REQUEST: u64 = 4;
        wire.send(json!({"id":LIMITS_REQUEST,"method":"account/rateLimits/read","params":{}}))
            .await?;
        let mut rpc_id = LIMITS_REQUEST;
        let mut pending: Option<Prompt> = None;
        loop {
            let message = tokio::select! {
                prompt = prompts.recv() => {
                    let Some(prompt) = prompt else { return Ok(()) };
                    if pending.is_some() || view.borrow().status != Status::Ready {
                        let _ = prompt.accepted.send(Err("A turn is already in progress".into()));
                        continue;
                    }
                    rpc_id += 1;
                    view.send_modify(|state| {
                        state.status = Status::Working;
                        state.error = None;
                    });
                    let input = json!([{"type": "text", "text": prompt.text}]);
                    let mut params = json!({"threadId":thread,"input":input});
                    if let Some(model) = &prompt.model { params["model"] = json!(model); }
                    wire.send(json!({
                        "id": rpc_id,
                        "method": "turn/start",
                        "params": params
                    })).await?;
                    pending = Some(prompt);
                    continue;
                }
                incoming = wire.read() => incoming?,
            };

            if let Some(method) = message["method"].as_str() {
                let params = &message["params"];
                if message.get("id").is_some() {
                    wire.unsupported(&message).await?;
                } else if method == "account/rateLimits/updated" {
                    let limits = &params["rateLimits"];
                    if limits["limitId"].as_str().is_none_or(|id| id == "codex") {
                        view.send_modify(|state| state.limits = account_limits(limits));
                    }
                } else if params["threadId"] == thread
                    && matches!(
                        method,
                        "thread/tokenUsage/updated"
                            | "turn/started"
                            | "turn/completed"
                            | "item/agentMessage/delta"
                            | "item/started"
                            | "item/completed"
                    )
                {
                    view.send_modify(|state| update(state, method, params));
                }
                continue;
            }
            if message["id"] == LIMITS_REQUEST {
                if let Some(result) = message.get("result") {
                    let snapshot = result["rateLimitsByLimitId"]
                        .get("codex")
                        .unwrap_or(&result["rateLimits"]);
                    view.send_modify(|state| state.limits = account_limits(snapshot));
                }
                continue;
            }
            if message["id"] != rpc_id {
                continue;
            }
            let Some(prompt) = pending.take() else {
                continue;
            };
            if let Some(error) = message.get("error") {
                let detail = error["message"]
                    .as_str()
                    .unwrap_or("Codex rejected the turn")
                    .to_owned();
                view.send_modify(|state| {
                    state.status = Status::Ready;
                    state.error = Some(detail.clone());
                });
                let _ = prompt.accepted.send(Err(detail));
            } else {
                if let Some(model) = &prompt.model {
                    view.send_modify(|state| state.model = model.clone());
                }
                let tmp = session_path.with_extension("tmp");
                tokio::fs::write(&tmp, thread).await?;
                tokio::fs::rename(tmp, &session_path)
                    .await
                    .context("Saving Codex thread id")?;
                let _ = prompt.accepted.send(Ok(()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_generation_becomes_an_image_message_without_streaming_image_bytes() {
        let item = json!({"type":"imageGeneration","id":"i","status":"completed",
            "result":"iVBORw0KGgo=", "savedPath":"/example/image.png"});
        let message = chat_item(&item, "turn", 3).unwrap();
        assert_eq!(message.role, "image");
        assert_eq!(message.id.as_deref(), Some("i"));
        assert!(message.image.as_ref().unwrap().bytes.is_some());
        let json = serde_json::to_string(&message).unwrap();
        assert!(!json.contains("iVBOR"));
        assert!(
            chat_item(
                &json!({"type":"imageGeneration","status":"failed"}),
                "turn",
                0
            )
            .is_none()
        );
    }

    #[test]
    fn final_item_replaces_streamed_deltas() {
        let mut state = Conversation {
            context: None,
            limits: vec![],
            provider: "Codex",
            status: Status::Working,
            messages: vec![],
            activities: vec![],
            turn_started_at: Default::default(),
            models: vec![],
            model: String::new(),
            error: None,
        };
        for delta in ["one", " two"] {
            update(
                &mut state,
                "item/agentMessage/delta",
                &json!({"itemId":"a", "delta":delta}),
            );
        }
        assert_eq!(state.messages[0].text, "one two");
        update(
            &mut state,
            "item/started",
            &json!({"turnId":"t","item":{"type":"commandExecution","id":"cmd","command":"pwd"}}),
        );
        update(
            &mut state,
            "item/completed",
            &json!({"item":{"id":"a","type":"agentMessage","text":"one two!"}}),
        );
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].text, "one two!");
        assert!(state.messages[0].order < state.activities[0].order);
        let command_order = state.activities[0].order;
        update(
            &mut state,
            "item/completed",
            &json!({"turnId":"t","item":{"type":"commandExecution","id":"cmd","command":"pwd","aggregatedOutput":"/tmp"}}),
        );
        assert_eq!(state.activities.len(), 1);
        assert_eq!(state.activities[0].order, command_order);
    }
}
