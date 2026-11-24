use crate::chat::{Branch, Chat, Conversation, Status};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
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
#[derive(Serialize, Deserialize)]
pub struct PendingSource {
    pub session: u64,
    pub request: String,
}

pub struct Revision<'a> {
    pub session: u64,
    pub turn: &'a str,
    pub request: Option<&'a str>,
}

struct Entry {
    dir: PathBuf,
    summary: Summary,
    live: Option<Chat>,
    submission: Arc<tokio::sync::Mutex<()>>,
    hidden: bool,
    idle_since: Option<std::time::Instant>,
}
#[derive(Clone)]
pub struct Sessions {
    pub journal: Option<crate::postgres::PromptJournal>,
    entries: Arc<Mutex<BTreeMap<u64, Entry>>>,
    last_id: Arc<std::sync::atomic::AtomicU64>,
    start_chat: fn(PathBuf) -> Chat,
    prepare_branch: fn(&Path, &Branch) -> Result<()>,
}

impl Sessions {
    pub fn open(
        root: PathBuf,
        start_chat: fn(PathBuf) -> Chat,
        prepare_branch: fn(&Path, &Branch) -> Result<()>,
    ) -> Result<Self> {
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
                Ok(data) => serde_json::from_slice::<Summary>(&data)
                    .map(|row| Summary { id, ..row })
                    .unwrap_or_else(|error| {
                        eprintln!("Invalid summary for session {id}: {error}");
                        Summary::empty(id)
                    }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Summary::empty(id),
                Err(e) => {
                    eprintln!("Unreadable summary for session {id}: {e}");
                    Summary::empty(id)
                }
            };
            entries.insert(
                id,
                Entry {
                    submission: Default::default(),
                    hidden: dir.join("pending").exists(),
                    idle_since: None,
                    dir,
                    summary,
                    live: None,
                },
            );
        }
        Ok(Self {
            journal: None,
            last_id: Arc::new(std::sync::atomic::AtomicU64::new(
                *entries.last_key_value().unwrap().0,
            )),
            entries: Arc::new(Mutex::new(entries)),
            start_chat,
            prepare_branch,
        })
    }
    pub fn create(&self, revision: Option<Revision<'_>>) -> Result<Summary> {
        let mut entries = self.entries.lock().unwrap();
        use std::sync::atomic::Ordering;
        let id = self
            .last_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                last.checked_add(1)
            })
            .map_err(|_| anyhow::anyhow!("Session ID limit reached"))?
            + 1;
        let dir = entries[&1].dir.join("sessions").join(id.to_string());
        let mut seed = None;
        if let Some(revision) = &revision {
            let entry = entries
                .get(&revision.session)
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
                .position(|m| m.turn == revision.turn)
                .ok_or_else(|| anyhow::anyhow!("Unknown turn"))?;
            if index > 0 {
                seed = Some(Branch {
                    source: std::fs::canonicalize(&entry.dir)?,
                    through: prompts[index - 1].turn.clone(),
                });
            }
        }
        let tmp = entries[&1].dir.join("sessions").join(format!(".new-{id}"));
        if tmp.exists() {
            std::fs::remove_dir_all(&tmp)?;
        }
        std::fs::create_dir(&tmp)?;
        if let Some(revision) = &revision {
            let owner = revision.request.map(|request| PendingSource {
                session: revision.session,
                request: request.to_owned(),
            });
            std::fs::write(tmp.join("pending"), serde_json::to_vec(&owner)?)?;
        }
        if let Some(seed) = seed {
            (self.prepare_branch)(&tmp, &seed)?;
        }
        std::fs::rename(tmp, &dir)?;
        let summary = Summary::empty(id);
        entries.insert(
            id,
            Entry {
                dir,
                submission: Default::default(),
                hidden: revision.is_some(),
                idle_since: None,
                summary: summary.clone(),
                live: None,
            },
        );
        Ok(summary)
    }
    pub fn pending_branches(&self) -> Vec<(u64, PathBuf)> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, e)| e.hidden)
            .map(|(&id, e)| (id, e.dir.join("pending")))
            .collect()
    }

    pub fn submission(&self, id: u64) -> Option<(PathBuf, Arc<tokio::sync::Mutex<()>>)> {
        self.entries
            .lock()
            .unwrap()
            .get(&id)
            .filter(|entry| !entry.hidden)
            .map(|entry| (entry.dir.clone(), entry.submission.clone()))
    }

    pub fn publish(&self, id: u64) -> Result<()> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries
            .get_mut(&id)
            .ok_or_else(|| anyhow::anyhow!("Unknown session"))?;
        if entry.hidden {
            std::fs::remove_file(entry.dir.join("pending"))?;
            entry.hidden = false;
        }
        Ok(())
    }

    pub fn discard(&self, id: u64) -> Result<()> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get(&id)
            && entry.hidden
        {
            std::fs::remove_dir_all(&entry.dir)?;
            entries.remove(&id);
        }
        Ok(())
    }

    pub fn reap_idle(&self, grace: std::time::Duration) {
        let now = std::time::Instant::now();
        for (&id, entry) in self.entries.lock().unwrap().iter_mut() {
            let Some(chat) = &entry.live else { continue };
            if chat.prompts.strong_count() != 1
                || !matches!(chat.view.borrow().status, Status::Ready | Status::Offline)
            {
                entry.idle_since = None;
                continue;
            }
            if now.duration_since(*entry.idle_since.get_or_insert(now)) >= grace {
                if !chat.view.borrow().messages.is_empty() {
                    entry.summary = Summary::from_view(id, &chat.view.borrow());
                }
                entry.live.take();
                entry.idle_since = None;
            }
        }
    }

    pub fn list(&self) -> Vec<Summary> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .rev()
            .filter(|(_, entry)| !entry.hidden)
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
    pub fn recover(&self, id: u64) -> Option<Chat> {
        {
            let mut entries = self.entries.lock().unwrap();
            let entry = entries.get_mut(&id)?;
            if entry
                .live
                .as_ref()
                .is_some_and(|chat| chat.view.borrow().status == Status::Offline)
            {
                entry.live.take();
            }
        }
        self.chat(id)
    }

    pub fn chat(&self, id: u64) -> Option<Chat> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.get_mut(&id)?;
        entry.idle_since = None;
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
