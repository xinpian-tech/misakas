use anyhow::Result;
use serde::Serialize;
use std::sync::{Arc, OnceLock};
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
    pub extra_root: Option<std::path::PathBuf>,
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
    pub activity_version: u64,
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

pub const IMAGE_LIMIT: usize = 16 * 1024 * 1024;
pub const SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Branch {
    pub source: std::path::PathBuf,
    pub through: String,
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
    snapshots: Arc<OnceLock<watch::Receiver<Arc<str>>>>,
    pub prompts: mpsc::Sender<Prompt>,
    pub view: watch::Receiver<Conversation>,
}

impl Chat {
    /// Serialize at most one full snapshot per interval, shared by all SSE subscribers.
    pub fn snapshots(&self) -> watch::Receiver<Arc<str>> {
        self.snapshots
            .get_or_init(|| {
                let mut view = self.view.clone();
                let serialize = |state: &Conversation| {
                    Arc::<str>::from(
                        serde_json::to_string(state).expect("serializable conversation"),
                    )
                };
                let (tx, rx) = watch::channel(serialize(&view.borrow_and_update()));
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = tx.closed() => break,
                            changed = view.changed() => if changed.is_err() { break; }
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                        tx.send_replace(serialize(&view.borrow_and_update()));
                    }
                });
                rx
            })
            .clone()
    }

    pub fn start(adapter: impl ChatAdapter) -> Self {
        let (prompts, rx) = mpsc::channel(8);
        let (tx, view) = watch::channel(Conversation {
            context: None,
            limits: vec![],
            provider: adapter.name(),
            status: Status::Connecting,
            messages: vec![],
            activities: vec![],
            activity_version: 0,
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
        Self {
            prompts,
            view,
            snapshots: Default::default(),
        }
    }
}
