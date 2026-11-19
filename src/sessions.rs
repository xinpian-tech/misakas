use crate::chat::{Chat, Conversation, Status};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Summary {
    pub id: u64,
    pub title: String,
    pub preview: String,
}
impl Summary {
    fn empty(id: u64) -> Self {
        Self {
            id,
            title: "New chat".into(),
            preview: String::new(),
        }
    }
    fn from_view(id: u64, view: &Conversation) -> Self {
        let mut row = Self::empty(id);
        if let Some(first) = view.messages.iter().find(|m| m.role == "user") {
            row.title = first.text.chars().take(80).collect();
        }
        if let Some(last) = view.messages.last() {
            row.preview = last.text.chars().take(160).collect();
        }
        row
    }
}
struct Entry {
    dir: PathBuf,
    summary: Summary,
    live: Option<Chat>,
}
#[derive(Clone)]
pub struct Sessions {
    entries: Arc<Mutex<BTreeMap<u64, Entry>>>,
    start_chat: fn(PathBuf) -> Chat,
}

impl Sessions {
    pub fn open(root: PathBuf, start_chat: fn(PathBuf) -> Chat) -> Result<Self> {
        let folder = root.join("sessions");
        std::fs::create_dir_all(&folder)?;
        let mut dirs = vec![(1, root)];
        for entry in std::fs::read_dir(&folder)? {
            let entry = entry?;
            if let Ok(id) = entry.file_name().to_string_lossy().parse::<u64>()
                && id > 1
                && entry.file_type()?.is_dir()
            {
                dirs.push((id, entry.path()));
            }
        }
        let mut entries = BTreeMap::new();
        for (id, dir) in dirs {
            let summary = match std::fs::read(dir.join("summary.json")) {
                Ok(data) => serde_json::from_slice(&data)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Summary::empty(id),
                Err(e) => return Err(e.into()),
            };
            entries.insert(
                id,
                Entry {
                    dir,
                    summary,
                    live: None,
                },
            );
        }
        Ok(Self {
            entries: Arc::new(Mutex::new(entries)),
            start_chat,
        })
    }
    pub fn create(&self, revision: Option<(u64, &str)>) -> Result<Summary> {
        let mut entries = self.entries.lock().unwrap();
        let id = entries.last_key_value().unwrap().0 + 1;
        let dir = entries[&1].dir.join("sessions").join(id.to_string());
        let mut seed = None;
        if let Some((source, turn)) = revision {
            let entry = entries
                .get(&source)
                .ok_or_else(|| anyhow::anyhow!("Unknown source chat"))?;
            let chat = entry
                .live
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Open the source chat first"))?;
            let view = chat.view.borrow();
            anyhow::ensure!(
                view.status == Status::Ready,
                "Wait for the current turn to finish"
            );
            let prompts: Vec<_> = view.messages.iter().filter(|m| m.role == "user").collect();
            let index = prompts
                .iter()
                .position(|m| m.turn == turn)
                .ok_or_else(|| anyhow::anyhow!("Unknown turn"))?;
            if index > 0 {
                seed = Some(
                    serde_json::json!({"source":std::fs::canonicalize(&entry.dir)?, "through":prompts[index-1].turn}),
                );
            }
        }
        let tmp = entries[&1].dir.join("sessions").join(format!(".new-{id}"));
        std::fs::create_dir_all(&tmp)?;
        if let Some(seed) = seed {
            std::fs::write(tmp.join("branch.json"), serde_json::to_vec(&seed)?)?;
        } else if tmp.join("branch.json").exists() {
            std::fs::remove_file(tmp.join("branch.json"))?;
        }
        std::fs::rename(tmp, &dir)?;
        let summary = Summary::empty(id);
        entries.insert(
            id,
            Entry {
                dir,
                summary: summary.clone(),
                live: None,
            },
        );
        Ok(summary)
    }
    pub fn list(&self) -> Vec<Summary> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .rev()
            .map(|(&id, entry)| {
                if let Some(chat) = &entry.live
                    && !chat.view.borrow().messages.is_empty()
                {
                    return Summary::from_view(id, &chat.view.borrow());
                }
                entry.summary.clone()
            })
            .collect()
    }
    pub fn chat(&self, id: u64) -> Option<Chat> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.get_mut(&id)?;
        Some(
            entry
                .live
                .get_or_insert_with(|| {
                    let chat = (self.start_chat)(entry.dir.clone());
                    let mut view = chat.view.clone();
                    let dir = entry.dir.clone();
                    tokio::spawn(async move {
                        while view.changed().await.is_ok() {
                            let summary = {
                                let state = view.borrow_and_update();
                                if state.status != Status::Ready || state.messages.is_empty() {
                                    continue;
                                }
                                Summary::from_view(id, &state)
                            };
                            let tmp = dir.join("summary.tmp");
                            let save = async {
                                tokio::fs::write(&tmp, serde_json::to_vec(&summary)?).await?;
                                tokio::fs::rename(tmp, dir.join("summary.json")).await?;
                                anyhow::Ok(())
                            };
                            if let Err(e) = save.await {
                                eprintln!("Saving chat preview: {e}");
                            }
                        }
                    });
                    chat
                })
                .clone(),
        )
    }
}
