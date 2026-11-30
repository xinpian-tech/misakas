use crate::chat::{Branch, Chat, Conversation, Status};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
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
/// What Misakas records about a session beside its conversation, in the session's `meta.json`.
///
/// The native chat list reads [`Summary`] and knows nothing of this; the Studio adapter
/// (`crate::agent_sessions`) reads it to answer Meka's session routes. A session made before this
/// file was written—every session on disk before the adapter existed—has none, and
/// [`Metadata::derived`] fills in only what the file system can tell: file times for the two
/// instants, and nothing for the rest. Inventing a working directory or a turn count for such a
/// session would state facts it never recorded, so those stay absent and zero, respectively.
#[derive(Clone, Serialize, Deserialize)]
pub struct Metadata {
    /// RFC 3339 UTC, when the session's directory was made.
    pub created_at: String,
    /// RFC 3339 UTC, when the conversation was last recorded as changed.
    pub updated_at: String,
    /// The canonical directory the agent runs in, when it was recorded. Absent for a legacy
    /// session, which never recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
    /// Turns on record. Zero for a legacy session, whose turns were never counted here.
    #[serde(default)]
    pub turn_count: u64,
}

impl Metadata {
    /// A new session's record, made now.
    fn new() -> Self {
        let now = rfc3339(SystemTime::now());
        Self {
            created_at: now.clone(),
            updated_at: now,
            working_directory: std::env::current_dir()
                .ok()
                .and_then(|dir| std::fs::canonicalize(dir).ok())
                .map(|dir| dir.to_string_lossy().into_owned()),
            turn_count: 0,
        }
    }

    /// The little a session with no `meta.json` still tells: its folder's birth time for
    /// `created_at` and its summary's last write for `updated_at`. Both are the file system's
    /// reckoning, not a recorded instant, and a summary replaced by rename can make the birth
    /// time later than the session's first turn. Never fails, since a record must exist.
    fn derived(dir: &Path) -> Self {
        let folder = std::fs::metadata(dir).ok();
        let summary = std::fs::metadata(dir.join("summary.json")).ok();
        let created = folder
            .as_ref()
            .and_then(birth_or_modified)
            .unwrap_or(UNIX_EPOCH);
        let updated = summary
            .as_ref()
            .and_then(|metadata| metadata.modified().ok())
            .or_else(|| folder.as_ref().and_then(birth_or_modified))
            .unwrap_or(created);
        Self {
            created_at: rfc3339(created),
            updated_at: rfc3339(updated),
            working_directory: None,
            turn_count: 0,
        }
    }

    /// Whether both instants are ones the wire can carry. A file an outside hand wrote may hold
    /// anything; a row that cannot be serialized as RFC 3339 is replaced by what the folder says.
    fn is_valid(&self) -> bool {
        parse_rfc3339(&self.created_at).is_some() && parse_rfc3339(&self.updated_at).is_some()
    }
}

fn birth_or_modified(metadata: &std::fs::Metadata) -> Option<SystemTime> {
    metadata.created().or_else(|_| metadata.modified()).ok()
}

/// A session as a front end other than the native chat list reads it: its summary, the metadata
/// recorded beside it, and—when this process already holds its chat—what that chat says now.
///
/// Reading one never starts a chat. A chat is started only by [`Sessions::chat`], which an
/// earlier request has already done for a session this process holds; a listing must not spawn a
/// provider process per row.
pub struct SessionInfo {
    pub id: u64,
    pub title: String,
    pub preview: String,
    /// `turn_count` here is the larger of what was recorded and what a resident chat holds.
    pub metadata: Metadata,
    /// Whether this process holds the chat. False for a dormant session, including a legacy one.
    pub resident: bool,
    /// Whether a turn is running on the chat this process holds.
    pub turn_in_flight: bool,
}

/// The turns a conversation holds, as the restored history names them. A turn with no id is not
/// one the provider recorded, and counting it would inflate the total.
fn turn_count(view: &Conversation) -> u64 {
    view.messages
        .iter()
        .map(|message| message.turn.as_str())
        .chain(
            view.activities
                .iter()
                .map(|activity| activity.turn.as_str()),
        )
        .filter(|turn| !turn.is_empty())
        .collect::<BTreeSet<_>>()
        .len() as u64
}

/// `time` as RFC 3339 in UTC, to the second. A time before the epoch reads as the epoch: a
/// session folder cannot have been made then, and a negative instant is not one the wire carries.
pub(crate) fn rfc3339(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let days = i64::try_from(seconds / 86_400).unwrap_or(0);
    let of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    )
}

/// The Unix second `text` names, when it is an RFC 3339 instant this adapter can read: a date and
/// a time with seconds, an optional fraction, and `Z` or a `±HH:MM` offset. Fractions are
/// dropped, since every instant this adapter records has second resolution.
pub(crate) fn parse_rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = text.get(range)?;
        if slice.is_empty() || !slice.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        slice.parse().ok()
    };
    if bytes.len() < 20 || bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    let year = digits(0..4)?;
    let month = digits(5..7)?;
    let day = digits(8..10)?;
    if !matches!(bytes.get(10), Some(b'T' | b't')) {
        return None;
    }
    if bytes.get(13) != Some(&b':') || bytes.get(16) != Some(&b':') {
        return None;
    }
    let hour = digits(11..13)?;
    let minute = digits(14..16)?;
    let second = digits(17..19)?;
    let mut at = 19;
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        let start = at;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        if at == start {
            return None;
        }
    }
    let offset = match bytes.get(at)? {
        b'Z' | b'z' => {
            at += 1;
            0
        }
        sign @ (b'+' | b'-') => {
            if bytes.get(at + 3) != Some(&b':') {
                return None;
            }
            let hours = digits(at + 1..at + 3)?;
            let minutes = digits(at + 4..at + 6)?;
            at += 6;
            let offset = hours * 3_600 + minutes * 60;
            if *sign == b'-' { -offset } else { offset }
        }
        _ => return None,
    };
    if at != bytes.len() || !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if day < 1 || day > i64::from(days_in_month(year, month)) {
        return None;
    }
    let days = days_from_civil(year, month as u32, day as u32);
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second - offset)
}

fn days_in_month(year: i64, month: i64) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

/// The civil date `days` after 1970-01-01, as Howard Hinnant's algorithm gives it.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = (z - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// The days from 1970-01-01 to `year`-`month`-`day`, the inverse of [`civil_from_days`].
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 { month - 3 } else { month + 9 } as i64;
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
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
    /// The record beside the conversation, shared with the task that keeps `summary.json` current.
    meta: Arc<Mutex<Metadata>>,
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
            let meta = match std::fs::read(dir.join("meta.json")) {
                Ok(bytes) => serde_json::from_slice::<Metadata>(&bytes)
                    .ok()
                    .filter(Metadata::is_valid)
                    .unwrap_or_else(|| {
                        eprintln!(
                            "Invalid metadata for session {id}; reading its folder's times instead"
                        );
                        Metadata::derived(&dir)
                    }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Metadata::derived(&dir),
                Err(e) => {
                    eprintln!("Unreadable metadata for session {id}: {e}");
                    Metadata::derived(&dir)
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
                    meta: Arc::new(Mutex::new(meta)),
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
        let meta = Metadata::new();
        std::fs::write(tmp.join("meta.json"), serde_json::to_vec(&meta)?)?;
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
                meta: Arc::new(Mutex::new(meta)),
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

    /// Every visible session, oldest id first, as a front end other than the native list reads
    /// it. Never starts a chat: a listing reads what is already on disk and in memory, so asking
    /// for the list does not launch a provider process per row.
    ///
    /// A session still being prepared for a revision is hidden, as it is from the native list. A
    /// chat this process already holds contributes its live facts; a dormant one contributes only
    /// what was recorded.
    pub fn session_infos(&self) -> Vec<SessionInfo> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, entry)| !entry.hidden)
            .map(|(&id, entry)| session_info_of(id, entry))
            .collect()
    }

    /// One visible session, or none when no visible session has that id. Never starts a chat.
    pub fn session_info(&self, id: u64) -> Option<SessionInfo> {
        let entries = self.entries.lock().unwrap();
        let entry = entries.get(&id).filter(|entry| !entry.hidden)?;
        Some(session_info_of(id, entry))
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
                    let recorded = entry.meta.clone();
                    // What the last write recorded as said. The first observation of a chat is
                    // usually Codex replaying the thread rather than a new turn, and bumping
                    // `updated_at` for a replay would make merely opening a session look like a
                    // change—unread again, and moved up the list.
                    let mut shown = entry.summary.clone();
                    let mut view = chat.view.clone();
                    let dir = entry.dir.clone();
                    tokio::spawn(async move {
                        while view.changed().await.is_ok() {
                            let (summary, turns, ready) = {
                                let state = view.borrow_and_update();
                                if state.messages.is_empty() {
                                    continue;
                                }
                                (
                                    Summary::from_view(id, &state),
                                    turn_count(&state),
                                    state.status == Status::Ready,
                                )
                            };
                            let said =
                                summary.title != shown.title || summary.preview != shown.preview;
                            if said {
                                shown = summary.clone();
                            }
                            {
                                let mut metadata = recorded.lock().unwrap();
                                metadata.turn_count = metadata.turn_count.max(turns);
                                if said {
                                    metadata.updated_at = rfc3339(SystemTime::now());
                                }
                            }
                            // A running turn is a change from its first moment, but the files are
                            // written once it settles: a stream of deltas must not be a stream of
                            // writes. A resident session's record still reads as current.
                            if !ready {
                                continue;
                            }
                            let metadata = recorded.lock().unwrap().clone();
                            let summary_tmp = dir.join("summary.tmp");
                            let meta_tmp = dir.join("meta.tmp");
                            let save = async {
                                tokio::fs::write(&summary_tmp, serde_json::to_vec(&summary)?)
                                    .await?;
                                tokio::fs::rename(&summary_tmp, dir.join("summary.json")).await?;
                                tokio::fs::write(&meta_tmp, serde_json::to_vec(&metadata)?).await?;
                                tokio::fs::rename(&meta_tmp, dir.join("meta.json")).await?;
                                anyhow::Ok(())
                            };
                            if let Err(e) = save.await {
                                eprintln!("Saving the session's record: {e}");
                            }
                        }
                    });
                    chat
                })
                .clone(),
        )
    }
}

/// A session's record, with the live facts of a chat this process already holds.
fn session_info_of(id: u64, entry: &Entry) -> SessionInfo {
    let (summary, resident, turn_in_flight, turns) = match &entry.live {
        Some(chat) => {
            let view = chat.view.borrow();
            let summary = if view.messages.is_empty() {
                entry.summary.clone()
            } else {
                Summary::from_view(id, &view)
            };
            (
                summary,
                true,
                view.status == Status::Working,
                turn_count(&view),
            )
        }
        None => (entry.summary.clone(), false, false, 0),
    };
    let mut metadata = entry.meta.lock().unwrap().clone();
    metadata.turn_count = metadata.turn_count.max(turns);
    SessionInfo {
        id,
        title: summary.title,
        preview: summary.preview,
        metadata,
        resident,
        turn_in_flight,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn instants_are_written_as_rfc3339_utc() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_704_164_645)),
            "2024-01-02T03:04:05Z"
        );
        // A leap day, and the day after it.
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_709_164_800)),
            "2024-02-29T00:00:00Z"
        );
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_709_251_200)),
            "2024-03-01T00:00:00Z"
        );
    }

    #[test]
    fn rfc3339_instants_are_read_back_including_offsets() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2024-01-02T03:04:05Z"), Some(1_704_164_645));
        assert_eq!(
            parse_rfc3339("2024-01-02T03:04:05.999Z"),
            Some(1_704_164_645)
        );
        // The same instant in an offset, and one behind UTC.
        assert_eq!(
            parse_rfc3339("2024-01-02T11:04:05+08:00"),
            Some(1_704_164_645)
        );
        assert_eq!(
            parse_rfc3339("2024-01-01T22:04:05-05:00"),
            Some(1_704_164_645)
        );
        for bad in [
            "",
            "2024-01-02",
            "2024-13-02T03:04:05Z",
            "2024-02-30T03:04:05Z",
            "2024-01-02T24:04:05Z",
            "2024-01-02T03:04:05",
            "2024-01-02T03:04:05+8:00",
            "2024-01-02T03:04:05Z ",
            "2024-01-02 03:04:05Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn every_written_instant_reads_back_the_same_second() {
        for seconds in [
            0,
            1,
            951_782_400,
            1_704_164_645,
            2_147_483_647,
            4_102_444_800,
        ] {
            let text = rfc3339(UNIX_EPOCH + Duration::from_secs(seconds));
            assert_eq!(parse_rfc3339(&text), Some(seconds as i64), "{text}");
        }
    }
}
