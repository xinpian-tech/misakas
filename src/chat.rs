use anyhow::Result;
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Clone, Serialize)]
pub struct Message {
    pub order: usize,
    pub turn: String,
    pub role: &'static str,
    pub text: String,
    pub id: Option<String>,
    #[serde(skip)]
    pub image: Option<GeneratedImage>,
}

#[derive(Clone)]
pub struct GeneratedImage {
    pub path: Option<std::path::PathBuf>,
    pub bytes: Option<axum::body::Bytes>,
}

#[derive(Clone, Serialize, Default)]
pub struct Activity {
    pub order: usize,
    pub id: String,
    pub turn: String,
    pub title: String,
    pub input: String,
    pub output: String,
    pub status: String,
}

#[derive(Clone, Serialize, Default)]
pub struct Model {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Serialize)]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub window_tokens: Option<u64>,
}

#[derive(Clone, Serialize)]
pub struct LimitWindow {
    pub used_percent: u64,
    pub minutes: Option<u64>,
    pub resets_at: Option<i64>,
}

#[derive(Clone, Serialize)]
pub struct Conversation {
    pub context: Option<ContextUsage>,
    pub limits: Vec<LimitWindow>,
    pub provider: &'static str,
    pub status: Status,
    pub messages: Vec<Message>,
    pub activities: Vec<Activity>,
    pub turn_started_at: std::collections::BTreeMap<String, i64>,
    pub models: Vec<Model>,
    pub model: String,
    pub error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Connecting,
    Ready,
    Working,
    Offline,
}

pub struct Prompt {
    pub model: Option<String>,
    pub text: String,
    pub accepted: oneshot::Sender<Result<(), String>>,
}

/// An adapter owns its provider's process, credentials flow and session identity.
/// It publishes a complete view so subscribers can attach in the middle of a turn.
pub trait ChatAdapter: Send + 'static {
    fn name(&self) -> &'static str;
    fn run(
        self,
        prompts: mpsc::Receiver<Prompt>,
        view: watch::Sender<Conversation>,
    ) -> impl Future<Output = Result<()>> + Send;
}

#[derive(Clone)]
pub struct Chat {
    pub prompts: mpsc::Sender<Prompt>,
    pub view: watch::Receiver<Conversation>,
}

impl Chat {
    pub fn start(adapter: impl ChatAdapter) -> Self {
        let (prompts, rx) = mpsc::channel(8);
        let (tx, view) = watch::channel(Conversation {
            context: None,
            limits: vec![],
            provider: adapter.name(),
            status: Status::Connecting,
            messages: vec![],
            activities: vec![],
            turn_started_at: Default::default(),
            models: vec![],
            model: String::new(),
            error: None,
        });
        tokio::spawn(async move {
            let result = adapter.run(rx, tx.clone()).await;
            tx.send_modify(|state| {
                state.status = Status::Offline;
                state.error = Some(
                    result
                        .err()
                        .map(|e| format!("{e:#}"))
                        .unwrap_or_else(|| "Adapter stopped".into()),
                );
            });
        });
        Self { prompts, view }
    }
}
