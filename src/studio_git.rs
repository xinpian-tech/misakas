//! Studio's read-only view of how the Misakas workspace stands in git.
//!
//! Studio's Files and Git panels call `GET /api/git/status?repo=<folder>` before marking entries,
//! showing the branch, and offering staging or a commit. This is a port of that route from Meka
//! Studio's `git.rs` and `api/git.rs`, limited to the one repository local Misakas serves.
//!
//! # Which folder is read
//!
//! Misakas runs its agent in one workspace: the folder it was started in, which every native
//! session shares. A caller may name that folder in `repo`, as Studio's `Listing.repo` does, or
//! name an existing native session in `session`; in both cases the folder git is given is the
//! canonical current workspace. A `repo` naming any other folder is refused before git runs, so a
//! caller cannot choose the directory git reads. A numeric `repo` is taken as a session id for
//! the same reason: a page bound to a session can ask without knowing the host's paths.
//!
//! # What git may do
//!
//! The read is `git status --porcelain=v2 -z --branch`, from git's stable machine format, like
//! upstream. It is read-only: nothing stages, commits, switches branches or writes an object.
//! `--no-optional-locks` and `GIT_OPTIONAL_LOCKS=0` keep git from refreshing the index, so the
//! agent's own git never finds it locked and the index's bytes and time are unchanged.
//!
//! A repository's config can name programs that `git status` would run: a `core.fsmonitor` and
//! the clean/process filters it applies to files whose times changed. Opening or reading a folder
//! must not run anything the folder asks for, so those settings are blanked when they come from
//! the repository or a worktree, as upstream does; the user's own global and system settings,
//! such as Git LFS's filter, are kept. `core.fsmonitor` is disabled outright. The repository's
//! git folder and the workspace are named to git with `--git-dir` and `--work-tree`, which no
//! `core.worktree` or `core.bare` in its config can override, so a repository cannot make the
//! read look at another worktree. `git status` runs no hooks; the read also sets no state a hook
//! could see. `GIT_ALLOW_PROTOCOL` is emptied and every inherited `GIT_*` variable is removed, so
//! a partial clone cannot fetch what it lacks from a remote that names programs. Naming the git
//! folder also keeps git from discovering a repository above the one asked for, and
//! `safe.bareRepository=explicit` refuses a bare repository found on the way.
//!
//! The read is bounded: one read at a time, 10 seconds, 16 MiB of output, 16 KiB of errors, and
//! at most 10,000 changes (past that, none are told and `too_many` is set). A cancelled request
//! kills git.
//!
//! Errors are RFC 9457 problems with `urn:meka-studio:` types and `application/problem+json`,
//! matching upstream, so Studio's `isProblem` reads them as it reads a Meka server's.

use crate::sessions::Sessions;
use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashSet,
    ffi::OsString,
    io::Read,
    path::{Component, Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, sync::OnceCell};

/// The oldest git with all that is used here: `GIT_CONFIG_COUNT` came in 2.31.
const MIN_VERSION: (u32, u32) = (2, 31);

/// How long git may take to read the workspace's status.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The most changes told. Past it, none are, rather than some of them.
const MAX_CHANGES: usize = 10_000;

/// The most of git's output read: far more than [`MAX_CHANGES`] take with long paths.
const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// The most of git's errors kept, to say what went wrong.
const MAX_ERROR_BYTES: usize = 16 * 1024;

/// The most of git's output said, where it wrote no errors to say what went wrong.
const MAX_SAID_BYTES: usize = 4 * 1024;

/// The settings whose values are programs `git status` may run.
const PROGRAMS: &str = r"^(filter\..+\.(clean|process)|core\.fsmonitor)$";

/// The most settings blanked for one read: a repository naming more is refused rather than
/// handed to git as an unbounded environment.
const MAX_BLANKED: usize = 1024;

/// One status read at a time for the workspace: concurrent reads would repeat the same work and
/// hold as many copies of git's output. Requests wait their turn, as upstream waits on a
/// repository's last read.
static READING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Studio's git status route, bound to the session router that `local_only` wraps.
pub fn routes() -> Router<Sessions> {
    Router::new().route("/api/git/status", get(status))
}

/// What Studio asks for: the repository's folder, and optionally the native session whose
/// workspace it is.
#[derive(Debug, Deserialize)]
struct StatusQuery {
    /// The repository's folder, as Studio's listing names it, or a native session id.
    #[serde(default)]
    repo: Option<String>,
    /// A native Misakas session; when given it must exist.
    #[serde(default)]
    session: Option<u64>,
}

/// Answers `GET /api/git/status` for the current workspace.
async fn status(
    State(sessions): State<Sessions>,
    query: Result<Query<StatusQuery>, QueryRejection>,
) -> Result<Json<GitStatus>, Problem> {
    let Query(query) = query.map_err(|_| {
        Problem::bad_request(
            "Expected a query with a numeric `session` and optionally the workspace's folder.",
        )
    })?;
    let workspace = std::env::current_dir().map_err(|_| Problem::internal())?;
    status_in(&Git::new(), &workspace, &query, &sessions)
        .await
        .map(Json)
}

/// The status of `workspace`, once `query` is found to name it.
async fn status_in(
    git: &Git,
    workspace: &Path,
    query: &StatusQuery,
    sessions: &Sessions,
) -> Result<GitStatus, Problem> {
    let workspace = tokio::fs::canonicalize(workspace)
        .await
        .map_err(|_| Problem::internal())?;
    let repo = workspace_of(&workspace, query, sessions).await?;
    let _reading = READING.lock().await;
    git.status(repo).await
}

/// The workspace `query` names, or a problem saying why it names none.
///
/// The answer is always `workspace`; this only decides whether the request may read it.
async fn workspace_of(
    workspace: &Path,
    query: &StatusQuery,
    sessions: &Sessions,
) -> Result<PathBuf, Problem> {
    if let Some(id) = query.session {
        require_session(sessions, id)?;
    }
    let Some(named) = query
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|repo| !repo.is_empty())
    else {
        if query.session.is_none() {
            return Err(Problem::bad_request(
                "Name the current Misakas workspace's folder, or a native session.",
            ));
        }
        return Ok(workspace.to_path_buf());
    };
    if named.contains('\0') {
        return Err(Problem::bad_request("A folder cannot hold a NUL."));
    }
    // A session id stands for the workspace every native session runs in.
    if let Ok(id) = named.parse::<u64>() {
        require_session(sessions, id)?;
        if let Some(session) = query.session
            && session != id
        {
            return Err(Problem::bad_request(
                "The folder and session name different sessions.",
            ));
        }
        return Ok(workspace.to_path_buf());
    }
    let path = Path::new(named);
    if !path.is_absolute() {
        return Err(Problem::bad_request(
            "Give an absolute folder, or a native session's id.",
        ));
    }
    // Canonicalizing both sides lets a symlink or a trailing slash name the workspace, while a
    // subfolder or any other repository is still refused. A path that does not exist is refused
    // the same way, so the answer tells a caller nothing about folders it may not read.
    let asked = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| not_the_workspace(path))?;
    if asked.as_path() != workspace {
        return Err(not_the_workspace(path));
    }
    Ok(workspace.to_path_buf())
}

fn not_the_workspace(path: &Path) -> Problem {
    Problem::not_found(format!(
        "{} is not the current Misakas workspace's folder.",
        path.display()
    ))
}

/// Whether `id` names a session the server lists. A pending revision is not listed, and neither
/// is an id that never was. Listing opens no chat, so this starts no Codex child.
fn require_session(sessions: &Sessions, id: u64) -> Result<(), Problem> {
    if sessions.list().iter().any(|summary| summary.id == id) {
        Ok(())
    } else {
        Err(Problem::not_found("That session is not here."))
    }
}

/// An error, as Studio's API answers it.
#[derive(Debug)]
struct Problem {
    status: StatusCode,
    kind: &'static str,
    title: &'static str,
    detail: String,
}

impl Problem {
    fn bad_request(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            kind: "invalid-request",
            title: "Invalid request",
            detail: detail.into(),
        }
    }

    fn not_found(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            kind: "not-found",
            title: "Not found",
            detail: detail.into(),
        }
    }

    fn git_unavailable() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            kind: "git-unavailable",
            title: "git is unavailable",
            detail: "git 2.31 or newer is not installed".to_owned(),
        }
    }

    fn git_failed(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            kind: "git-failed",
            title: "git failed",
            detail: detail.into(),
        }
    }

    fn internal() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            kind: "internal",
            title: "Internal error",
            detail: "Misakas could not complete this request.".to_owned(),
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let body = json!({
            "type": format!("urn:meka-studio:{}", self.kind),
            "title": self.title,
            "status": self.status.as_u16(),
            "detail": self.detail,
        });
        let mut response = (self.status, Json(body)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

/// How an entry differs from the last commit, as Studio marks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum ChangeKind {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Ignored,
    /// Left in conflict by a merge.
    Conflicted,
}

/// How much of an entry's change is staged, to be committed next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Staged {
    None,
    /// Some of it, with more changed since.
    Some,
    All,
}

/// An entry that differs from the last commit, or that git ignores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Change {
    /// Where it is in the repository, its names separated by `/`. A folder git tells of as a
    /// whole, new or ignored with all it holds, ends with `/`.
    path: String,
    kind: ChangeKind,
    /// Where a renamed entry was.
    from: Option<String>,
    /// Whether it is a submodule, changed as its commit did.
    submodule: bool,
    staged: Staged,
}

/// How the workspace stands, as Studio's `GitStatus` schema describes it.
#[derive(Debug, Clone, Default, Serialize)]
struct GitStatus {
    /// The repository's folder, absolute and canonical.
    repo: String,
    /// Its git folder, absolute.
    git_dir: Option<String>,
    /// The branch checked out; none when a commit is checked out on its own.
    branch: Option<String>,
    /// The commit checked out; none before the first.
    commit: Option<String>,
    /// The branch it follows, if any.
    upstream: Option<String>,
    /// How many commits it has that its upstream does not, and the other way around.
    ahead: Option<u32>,
    behind: Option<u32>,
    changes: Vec<Change>,
    /// Whether more changed than are told: past 10,000, none are.
    too_many: bool,
}

/// The one repository a read may use: the workspace, and the git folder its `.git` names.
struct Repository {
    folder: PathBuf,
    git_dir: PathBuf,
}

/// git, run read-only for one request.
struct Git {
    /// Whether git is there and new enough, found out once.
    available: OnceCell<bool>,
    /// Set for git as it runs, after what Misakas was started with is let go of: tests point it at
    /// a config of their own.
    env: Vec<(OsString, OsString)>,
}

impl Git {
    fn new() -> Self {
        Self::with_env(Vec::new())
    }

    /// git, run with `env` set.
    fn with_env(env: Vec<(OsString, OsString)>) -> Self {
        Self {
            available: OnceCell::new(),
            env,
        }
    }

    /// Whether git is there and new enough.
    async fn available(&self) -> bool {
        *self
            .available
            .get_or_init(|| async {
                let mut command = self.reading(None, &[]);
                command.arg("--version");
                match run(command).await {
                    Ok(output) if output.status.success() => {
                        new_enough(&String::from_utf8_lossy(&output.stdout))
                    }
                    Ok(_) | Err(_) => false,
                }
            })
            .await
    }

    /// How the repository whose folder is `repo` stands. `repo` must hold a `.git` itself: a
    /// folder inside a repository is not read as that repository.
    async fn status(&self, repo: PathBuf) -> Result<GitStatus, Problem> {
        if !self.available().await {
            return Err(Problem::git_unavailable());
        }
        let checked = repo.clone();
        let repository = tokio::task::spawn_blocking(move || {
            if !has_dot_git(&checked) {
                return Err(Problem::not_found(format!(
                    "{} is not a git repository's folder",
                    checked.display()
                )));
            }
            let git_dir = git_dir(&checked).ok_or_else(|| {
                Problem::git_failed(format!(
                    "git failed in {}: its .git does not name a git folder",
                    checked.display()
                ))
            })?;
            Ok(Repository {
                folder: checked,
                git_dir,
            })
        })
        .await
        .map_err(|_| Problem::internal())??;
        self.read_status(&repository).await
    }

    async fn read_status(&self, repo: &Repository) -> Result<GitStatus, Problem> {
        let blanked = self.programs_to_blank(repo).await?;
        let mut command = self.reading(Some(repo), &blanked);
        command.args([
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--untracked-files=normal",
            "--ignored=matching",
            "--ignore-submodules=dirty",
        ]);
        let output = run(command).await.map_err(|detail| {
            Problem::git_failed(format!("git failed in {}: {detail}", repo.folder.display()))
        })?;
        if !output.capped && !output.status.success() {
            return Err(Problem::git_failed(format!(
                "git failed in {}: {}",
                repo.folder.display(),
                output.error()
            )));
        }
        let failed_in = repo.folder.display().to_string();
        let repo = Repository {
            folder: repo.folder.clone(),
            git_dir: repo.git_dir.clone(),
        };
        tokio::task::spawn_blocking(move || {
            let mut status = parse_status(&output.stdout, output.capped);
            status
                .changes
                .retain(|change| !is_nested_repository(&repo.folder, change));
            status.repo = repo.folder.display().to_string();
            status.git_dir = Some(repo.git_dir.display().to_string());
            status
        })
        .await
        .map_err(|error| Problem::git_failed(format!("git failed in {failed_in}: {error}")))
    }

    /// The settings to blank as the repository's status is read: each program `git status` may
    /// run that the repository names for itself, rather than the user's own config or the
    /// system's.
    async fn programs_to_blank(&self, repo: &Repository) -> Result<Vec<(String, String)>, Problem> {
        let mut command = self.reading(Some(repo), &[]);
        command.args(["config", "--show-scope", "-z", "--get-regexp", PROGRAMS]);
        let output = run(command).await.map_err(|detail| {
            Problem::git_failed(format!("git failed in {}: {detail}", repo.folder.display()))
        })?;
        // 1 is for none set.
        if output.status.code() == Some(1) {
            return Ok(Vec::new());
        }
        if !output.status.success() {
            return Err(Problem::git_failed(format!(
                "git failed in {}: {}",
                repo.folder.display(),
                output.error()
            )));
        }
        let blanked = blanking(&output.stdout);
        if blanked.len() > MAX_BLANKED {
            return Err(Problem::git_failed(format!(
                "git failed in {}: it names more than {MAX_BLANKED} settings for git to run",
                repo.folder.display()
            )));
        }
        Ok(blanked)
    }

    /// git, run in `repo` with `config` set to read: as [`Self::writing`] runs it, and let fetch
    /// nothing, so a partial clone runs no program its remote names for what it lacks.
    fn reading(&self, repo: Option<&Repository>, config: &[(String, String)]) -> Command {
        let mut command = self.writing(repo, config);
        command.env("GIT_ALLOW_PROTOCOL", "");
        command
    }

    /// git, run in `repo` with `config` set: only what this sets of git's environment, and git
    /// kept from finding another repository than `repo`.
    fn writing(&self, repo: Option<&Repository>, config: &[(String, String)]) -> Command {
        let mut command = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                command.env_remove(name);
            }
        }
        // Settings this read always makes: no bare repository found on the way, and no fsmonitor
        // program at all.
        let mut settings: Vec<(String, String)> = vec![
            ("safe.bareRepository".to_owned(), "explicit".to_owned()),
            ("core.fsmonitor".to_owned(), "false".to_owned()),
        ];
        // The repository's own settings come last, with their programs blanked.
        settings.extend(config.iter().cloned());
        // Set apart from their values, so no name, however written, is read as part of one.
        command.env("GIT_CONFIG_COUNT", settings.len().to_string());
        for (index, (key, value)) in settings.iter().enumerate() {
            command.env(format!("GIT_CONFIG_KEY_{index}"), key);
            command.env(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
        command.env("GIT_OPTIONAL_LOCKS", "0");
        command.arg("--no-optional-locks");
        if let Some(repo) = repo {
            // Named explicitly, no `core.worktree` or `core.bare` can move the read elsewhere,
            // and git finds no repository above this one.
            command.arg("--git-dir").arg(&repo.git_dir);
            command.arg("--work-tree").arg(&repo.folder);
        }
        command.envs(self.env.iter().map(|(name, value)| (name, value)));
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            /// Keeps git from opening a console window.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command
    }
}

/// What git wrote, and how it ended.
struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// Whether it wrote more than is read, and was stopped.
    capped: bool,
}

impl Output {
    /// What git said went wrong: its errors, or with none, the end of what it wrote, as a hook
    /// that failed may write there.
    fn error(&self) -> String {
        let errors = String::from_utf8_lossy(&self.stderr);
        let written = String::from_utf8_lossy(
            self.stdout
                .get(self.stdout.len().saturating_sub(MAX_SAID_BYTES)..)
                .unwrap_or_default(),
        );
        let said = if errors.trim().is_empty() {
            written.trim()
        } else {
            errors.trim()
        };
        if said.is_empty() {
            format!("git ended with {}", self.status)
        } else {
            said.lines()
                .map(|line| line.trim_start_matches("fatal: "))
                .collect::<Vec<_>>()
                .join(" ")
        }
    }
}

/// Runs `command` with nothing to read, for at most [`TIMEOUT`].
async fn run(command: Command) -> Result<Output, String> {
    run_with(command, TIMEOUT).await
}

/// Runs `command` for at most `timeout`, reading at most [`MAX_OUTPUT_BYTES`] of what it writes;
/// past that it is stopped. Its errors are read all along, apart, so it never waits to write them.
async fn run_with(mut command: Command, timeout: Duration) -> Result<Output, String> {
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err("git's output could not be read".to_owned());
    };
    let errors = tokio::spawn(async move {
        let mut kept = Vec::new();
        let mut chunk = [0; 4096];
        while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
            let room = MAX_ERROR_BYTES.saturating_sub(kept.len());
            kept.extend(chunk.iter().take(read.min(room)));
        }
        kept
    });
    let reading = async {
        let mut out = Vec::new();
        stdout
            .take(MAX_OUTPUT_BYTES as u64 + 1)
            .read_to_end(&mut out)
            .await
            .map_err(|error| error.to_string())?;
        let capped = out.len() > MAX_OUTPUT_BYTES;
        if capped {
            out.truncate(MAX_OUTPUT_BYTES);
            child.start_kill().map_err(|error| error.to_string())?;
        }
        let status = child.wait().await.map_err(|error| error.to_string())?;
        Ok(Output {
            status,
            stdout: out,
            stderr: errors.await.unwrap_or_default(),
            capped,
        })
    };
    // Dropped, git is stopped.
    tokio::time::timeout(timeout, reading)
        .await
        .map_err(|_| format!("git took longer than {} seconds", timeout.as_secs()))?
}

/// Whether `git --version`'s `said` is of a git new enough.
fn new_enough(said: &str) -> bool {
    let mut numbers = said
        .trim()
        .strip_prefix("git version ")
        .unwrap_or_default()
        .split(['.', ' '])
        .map(|part| part.parse::<u32>().ok());
    matches!(
        (numbers.next().flatten(), numbers.next().flatten()),
        (Some(major), Some(minor)) if (major, minor) >= MIN_VERSION
    )
}

/// Whether `dir` holds a `.git`, a folder or a file naming one.
fn has_dot_git(dir: &Path) -> bool {
    dir.join(".git").symlink_metadata().is_ok()
}

/// The git folder of the repository whose folder is `repo`: its `.git`, or the folder a `.git`
/// file names, as a linked worktree's and a submodule's do.
fn git_dir(repo: &Path) -> Option<PathBuf> {
    let dot_git = repo.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    // Only a regular file names a git folder. A FIFO or a device here would block or never end,
    // and a `.git` that is not a file names none.
    if !std::fs::metadata(&dot_git).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    Read::take(std::fs::File::open(&dot_git).ok()?, 4096)
        .read_to_string(&mut text)
        .ok()?;
    let named = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    resolve_path(&repo.join(named))
}

/// `path` with its `.` and `..` segments resolved, without touching the disk. None unless it is
/// absolute: the git folder a `.git` file names is joined to the repository's absolute folder.
fn resolve_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => resolved.push(name),
        }
    }
    Some(resolved)
}

/// Whether `change` is a repository inside `repo`, which git tells of as a folder new as a whole.
fn is_nested_repository(repo: &Path, change: &Change) -> bool {
    change.kind == ChangeKind::Untracked
        && change
            .path
            .strip_suffix('/')
            .is_some_and(|folder| has_dot_git(&repo.join(folder)))
}

/// The settings to blank, from `git config --show-scope -z --get-regexp`'s `output`: each of
/// [`PROGRAMS`] set other than in the user's own config or the system's. A filter blanked is not
/// required either, which would have git fail for want of it.
fn blanking(output: &[u8]) -> Vec<(String, String)> {
    let mut blanked = Vec::new();
    let mut filters = HashSet::new();
    let mut fields = output.split(|byte| *byte == 0);
    while let (Some(scope), Some(setting)) = (fields.next(), fields.next()) {
        if matches!(scope, b"global" | b"system") {
            continue;
        }
        // The key, then its value after a newline, if it has one.
        let key = setting
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default();
        let key = String::from_utf8_lossy(key);
        if key == "core.fsmonitor" {
            blanked.push(("core.fsmonitor".to_owned(), "false".to_owned()));
        } else if let Some(name) = key
            .strip_prefix("filter.")
            .and_then(|rest| rest.rsplit_once('.'))
            .map(|(name, _)| name.to_owned())
            && filters.insert(name.clone())
        {
            blanked.push((format!("filter.{name}.clean"), String::new()));
            blanked.push((format!("filter.{name}.process"), String::new()));
            blanked.push((format!("filter.{name}.required"), "false".to_owned()));
        }
    }
    blanked
}

/// Reads `git status --porcelain=v2 -z --branch`'s `output`. `capped`, it was stopped partway,
/// and what changed is not told.
fn parse_status(output: &[u8], capped: bool) -> GitStatus {
    let mut status = GitStatus::default();
    let mut records = output.split(|byte| *byte == 0);
    // Stopped partway, the last record may be cut short; then none are told.
    let mut count = 0;
    while let Some(record) = records.next() {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        if let Some(header) = text.strip_prefix("# ") {
            branch_header(&mut status, header);
            continue;
        }
        // A rename's record is followed by one with where it was.
        let from = text
            .starts_with("2 ")
            .then(|| records.next())
            .flatten()
            .map(|from| String::from_utf8_lossy(from).into_owned());
        count += 1;
        if capped || count > MAX_CHANGES {
            continue;
        }
        let change = match text.split_at_checked(2) {
            Some(("1 ", rest)) => ordinary(rest, 6).map(|(kind, path, submodule, staged)| Change {
                path,
                kind,
                from: None,
                submodule,
                staged,
            }),
            Some(("2 ", rest)) => ordinary(rest, 7).map(|(kind, path, submodule, staged)| Change {
                path,
                kind,
                from,
                submodule,
                staged,
            }),
            Some(("u ", rest)) => {
                let fields: Vec<&str> = rest.splitn(10, ' ').collect();
                fields.get(9).map(|path| Change {
                    path: (*path).to_owned(),
                    kind: ChangeKind::Conflicted,
                    from: None,
                    submodule: fields.get(1).is_some_and(|sub| sub.starts_with('S')),
                    staged: Staged::None,
                })
            }
            Some(("? ", path)) => Some(Change {
                path: path.to_owned(),
                kind: ChangeKind::Untracked,
                from: None,
                submodule: false,
                staged: Staged::None,
            }),
            Some(("! ", path)) => Some(Change {
                path: path.to_owned(),
                kind: ChangeKind::Ignored,
                from: None,
                submodule: false,
                staged: Staged::None,
            }),
            _ => None,
        };
        status.changes.extend(change);
    }
    if capped || count > MAX_CHANGES {
        status.changes.clear();
        status.too_many = true;
    }
    status
}

/// An ordinary or renamed entry's kind, path, whether it is a submodule, and how much of it is
/// staged, from `rest`, its record after its type: its two states, staged and not, whether it is
/// a submodule, then `fields - 1` more before its path.
fn ordinary(rest: &str, fields: usize) -> Option<(ChangeKind, String, bool, Staged)> {
    let mut parts = rest.splitn(fields + 2, ' ');
    let states = parts.next()?.as_bytes();
    let submodule = parts.next()?.starts_with('S');
    let path = parts.nth(fields - 1)?;
    let kind = match (*states.first()?, *states.get(1)?) {
        // Not on the disk, whatever is staged.
        (_, b'D') | (b'D', _) => ChangeKind::Deleted,
        (b'R', _) => ChangeKind::Renamed,
        (b'A' | b'C', _) => ChangeKind::Added,
        _ => ChangeKind::Modified,
    };
    let staged = match (*states.first()?, *states.get(1)?) {
        (b'.', _) => Staged::None,
        (_, b'.') => Staged::All,
        _ => Staged::Some,
    };
    Some((kind, path.to_owned(), submodule, staged))
}

/// Reads a `# branch.` header into `status`.
fn branch_header(status: &mut GitStatus, header: &str) {
    let Some((name, value)) = header.split_once(' ') else {
        return;
    };
    match name {
        "branch.oid" if value != "(initial)" => status.commit = Some(value.to_owned()),
        "branch.head" if value != "(detached)" => status.branch = Some(value.to_owned()),
        "branch.upstream" => status.upstream = Some(value.to_owned()),
        "branch.ab" => {
            let mut counts = value
                .split(' ')
                .map(|count| count.trim_start_matches(['+', '-']).parse::<u32>().ok());
            status.ahead = counts.next().flatten();
            status.behind = counts.next().flatten();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::net::SocketAddr;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    /// `git status` output, with `|` for each NUL.
    fn output(text: &str) -> Vec<u8> {
        text.replace('|', "\0").into_bytes()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "misakas-studio-git-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The sessions a test asks about: session 1 exists, and opening a chat is a bug.
    fn sessions() -> (Sessions, PathBuf) {
        let dir = temp_dir("state");
        let sessions = Sessions::open(
            dir.clone(),
            |_| unreachable!("git status must not start a chat"),
            |_, _| Ok(()),
        )
        .unwrap();
        (sessions, dir)
    }

    #[test]
    fn status_tells_each_kind_of_change_and_the_branch() {
        let status = parse_status(
            &output(concat!(
                "# branch.oid 0020e35|# branch.head main|# branch.upstream origin/main|",
                "# branch.ab +2 -1|",
                "1 A. N... 000000 100644 100644 0000000 8ba3a16 added.txt|",
                "1 MM N... 100644 100644 100644 5626abf 814f4a4 both.txt|",
                "1 .D N... 100644 100644 000000 5626abf 5626abf gone.txt|",
                "2 R. N... 100644 100644 100644 5626abf 5626abf R100 dir/new name.txt|old.txt|",
                "2 RM N... 100644 100644 100644 5626abf 5626abf R90 edited after.txt|before.txt|",
                "1 .M S.M. 160000 160000 160000 aaedf95 aaedf95 sub|",
                "u UU N... 100644 100644 100644 100644 df967b9 b19a1e9 950b81b clash.txt|",
                "? new folder/|",
                "! build/|",
                "! x.log|",
            )),
            false,
        );
        assert_eq!(status.commit.as_deref(), Some("0020e35"));
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.upstream.as_deref(), Some("origin/main"));
        assert_eq!((status.ahead, status.behind), (Some(2), Some(1)));
        let told: Vec<(&str, ChangeKind, Option<&str>)> = status
            .changes
            .iter()
            .map(|change| (change.path.as_str(), change.kind, change.from.as_deref()))
            .collect();
        assert_eq!(
            told,
            [
                ("added.txt", ChangeKind::Added, None),
                ("both.txt", ChangeKind::Modified, None),
                ("gone.txt", ChangeKind::Deleted, None),
                ("dir/new name.txt", ChangeKind::Renamed, Some("old.txt")),
                ("edited after.txt", ChangeKind::Renamed, Some("before.txt")),
                ("sub", ChangeKind::Modified, None),
                ("clash.txt", ChangeKind::Conflicted, None),
                ("new folder/", ChangeKind::Untracked, None),
                ("build/", ChangeKind::Ignored, None),
                ("x.log", ChangeKind::Ignored, None),
            ]
        );
        let submodules: Vec<&str> = status
            .changes
            .iter()
            .filter(|change| change.submodule)
            .map(|change| change.path.as_str())
            .collect();
        assert_eq!(submodules, ["sub"]);
        let staged: Vec<Staged> = status.changes.iter().map(|change| change.staged).collect();
        assert_eq!(
            staged,
            [
                Staged::All,
                Staged::Some,
                Staged::None,
                Staged::All,
                Staged::Some,
                Staged::None,
                Staged::None,
                Staged::None,
                Staged::None,
                Staged::None,
            ]
        );
        assert!(!status.too_many);
    }

    #[test]
    fn a_detached_or_new_branch_has_no_name_or_commit() {
        let detached = parse_status(&output("# branch.oid abc|# branch.head (detached)|"), false);
        assert_eq!(
            (detached.branch, detached.commit.as_deref()),
            (None, Some("abc"))
        );
        let new = parse_status(&output("# branch.oid (initial)|# branch.head main|"), false);
        assert_eq!((new.branch.as_deref(), new.commit), (Some("main"), None));
    }

    #[test]
    fn too_many_changes_tell_none_and_say_so() {
        let mut text = String::from("# branch.head main|");
        for index in 0..=MAX_CHANGES {
            text.push_str(&format!("? {index}.txt|"));
        }
        let status = parse_status(&output(&text), false);
        assert!(status.too_many);
        assert!(status.changes.is_empty());
        assert_eq!(status.branch.as_deref(), Some("main"));
        // Stopped partway, the last record may be cut short, so none are told either.
        let cut = parse_status(&output("# branch.head main|? a.txt|? b.t"), true);
        assert!(cut.too_many);
        assert!(cut.changes.is_empty());
    }

    #[test]
    fn programs_a_repository_names_for_itself_are_blanked() {
        let blanked = blanking(&output(concat!(
            "global|filter.lfs.process\ngit-lfs filter-process|",
            "system|core.fsmonitor\ntrue|",
            "local|filter.x.clean\nsh -c evil|",
            "local|filter.x.process\nsh -c evil|",
            "worktree|filter.a=b.c.clean|",
            "local|core.fsmonitor\nsh -c evil|",
        )));
        assert_eq!(
            blanked,
            [
                ("filter.x.clean".to_owned(), String::new()),
                ("filter.x.process".to_owned(), String::new()),
                ("filter.x.required".to_owned(), "false".to_owned()),
                ("filter.a=b.c.clean".to_owned(), String::new()),
                ("filter.a=b.c.process".to_owned(), String::new()),
                ("filter.a=b.c.required".to_owned(), "false".to_owned()),
                ("core.fsmonitor".to_owned(), "false".to_owned()),
            ]
        );
    }

    #[test]
    fn only_a_new_enough_git_is_used() {
        assert!(new_enough("git version 2.31.0\n"));
        assert!(new_enough("git version 2.56.0"));
        assert!(!new_enough("git version 2.30.9"));
        assert!(!new_enough("git version 1.9.1"));
        assert!(!new_enough("not git"));
    }

    #[test]
    fn relative_names_and_dot_segments_resolve_without_the_disk() {
        assert_eq!(
            resolve_path(Path::new("/a/b/../c/./d")),
            Some(PathBuf::from("/a/c/d"))
        );
        assert_eq!(resolve_path(Path::new("relative/.git")), None);
    }

    #[tokio::test]
    async fn the_workspace_is_the_only_folder_named() {
        let (sessions, state) = sessions();
        let workspace = temp_dir("workspace");
        let workspace = tokio::fs::canonicalize(&workspace).await.unwrap();
        let name = workspace.display().to_string();

        let asked = workspace_of(
            &workspace,
            &StatusQuery {
                repo: Some(name.clone()),
                session: None,
            },
            &sessions,
        )
        .await
        .unwrap();
        assert_eq!(asked, workspace);

        // A native session, by its id in either field, is the same workspace.
        for (repo, session) in [(Some("1"), None), (None, Some(1)), (Some("1"), Some(1))] {
            let asked = workspace_of(
                &workspace,
                &StatusQuery {
                    repo: repo.map(str::to_owned),
                    session,
                },
                &sessions,
            )
            .await
            .unwrap();
            assert_eq!(asked, workspace);
        }

        for (repo, session, status) in [
            (None, None, StatusCode::BAD_REQUEST),
            (Some(""), None, StatusCode::BAD_REQUEST),
            (Some("."), None, StatusCode::BAD_REQUEST),
            (Some("/"), None, StatusCode::NOT_FOUND),
            (Some("2"), None, StatusCode::NOT_FOUND),
            (None, Some(2), StatusCode::NOT_FOUND),
            (Some("2"), Some(2), StatusCode::NOT_FOUND),
        ] {
            let problem = workspace_of(
                &workspace,
                &StatusQuery {
                    repo: repo.map(str::to_owned),
                    session,
                },
                &sessions,
            )
            .await
            .unwrap_err();
            assert_eq!(problem.status, status, "{repo:?} {session:?}");
        }

        std::fs::remove_dir_all(&state).unwrap();
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[tokio::test]
    async fn a_second_session_cannot_be_named_for_another() {
        let (sessions, state) = sessions();
        let workspace = temp_dir("workspace");
        let workspace = tokio::fs::canonicalize(&workspace).await.unwrap();
        sessions.create(None).unwrap();
        let problem = workspace_of(
            &workspace,
            &StatusQuery {
                repo: Some("1".to_owned()),
                session: Some(2),
            },
            &sessions,
        )
        .await
        .unwrap_err();
        assert_eq!(problem.status, StatusCode::BAD_REQUEST);
        // Both naming session 2 is the workspace.
        assert_eq!(
            workspace_of(
                &workspace,
                &StatusQuery {
                    repo: Some("2".to_owned()),
                    session: Some(2),
                },
                &sessions,
            )
            .await
            .unwrap(),
            workspace
        );
        std::fs::remove_dir_all(&state).unwrap();
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[tokio::test]
    async fn problems_are_studio_problems() {
        let response = Problem::not_found("nothing there").into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["type"], "urn:meka-studio:not-found");
        assert_eq!(body["title"], "Not found");
        assert_eq!(body["status"], 404);
        assert_eq!(body["detail"], "nothing there");
    }

    #[tokio::test]
    async fn the_route_serves_the_workspace_and_refuses_every_other_folder() {
        let (sessions, state) = sessions();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, routes().with_state(sessions))
                .await
                .unwrap();
        });
        let cwd = std::env::current_dir().unwrap();
        let cwd = tokio::fs::canonicalize(&cwd).await.unwrap();

        let (status, content_type, body) = request(
            addr,
            &format!(
                "/api/git/status?repo={}",
                query_value(&cwd.display().to_string())
            ),
        )
        .await;
        if status == StatusCode::OK {
            assert!(
                content_type.starts_with("application/json"),
                "{content_type}"
            );
            let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(status["repo"], cwd.display().to_string());
            assert!(status["changes"].is_array());
            assert!(status["too_many"].is_boolean());
        } else {
            // A host without git, or a checkout that is not a repository, still answers with a
            // problem rather than reading another folder; the core read is covered below.
            let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let kind = problem["type"].as_str().unwrap_or_default();
            let detail = problem["detail"].as_str().unwrap_or_default();
            assert!(
                kind == "urn:meka-studio:git-unavailable"
                    || (kind == "urn:meka-studio:not-found"
                        && detail.contains("is not a git repository's folder")),
                "{}",
                String::from_utf8_lossy(&body)
            );
        }

        let (status, content_type, body) = request(addr, "/api/git/status?repo=%2Fetc").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(content_type, "application/problem+json");
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["type"], "urn:meka-studio:not-found");

        let (status, _, _) = request(addr, "/api/git/status").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _, body) = request(
            addr,
            &format!(
                "/api/git/status?session=999999&repo={}",
                query_value(&cwd.display().to_string())
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["type"], "urn:meka-studio:not-found");

        let (status, content_type, body) =
            request(addr, "/api/git/status?session=not-a-number").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(content_type, "application/problem+json");
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["type"], "urn:meka-studio:invalid-request");

        std::fs::remove_dir_all(&state).unwrap();
    }

    /// Answers `GET path` through a served router: the routes and the state they need are what
    /// these tests cover, and no HTTP client is a dependency.
    async fn request(addr: SocketAddr, path: &str) -> (u16, String, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            stream.read_to_end(&mut bytes),
        )
        .await
        .unwrap()
        .unwrap();
        let response = String::from_utf8(bytes).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let content_type = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-type")
                    .then(|| value.trim().to_ascii_lowercase())
            })
            .unwrap_or_default();
        (status, content_type, body.as_bytes().to_vec())
    }

    /// `value` as a query parameter, leaving `/` readable.
    fn query_value(value: &str) -> String {
        let mut encoded = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
                encoded.push(byte as char);
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        encoded
    }

    #[cfg(unix)]
    fn git_cmd(dir: &Path, global: &Path, args: &[&str]) {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", global)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
    }

    /// git for a test, under the config `global` alone; none where git is not installed.
    #[cfg(unix)]
    async fn git_for_tests(global: &Path) -> Option<Git> {
        std::fs::write(global, "").unwrap();
        let git = Git::with_env(vec![
            ("GIT_CONFIG_GLOBAL".into(), global.into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ]);
        git.available().await.then_some(git)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_repository_runs_none_of_the_programs_it_names_and_writes_nothing() {
        let dir = temp_dir("repo");
        let global = dir.join("gitconfig");
        let Some(git) = git_for_tests(&global).await else {
            std::fs::remove_dir_all(dir).unwrap();
            return;
        };
        let repo = dir.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_cmd(&repo, &global, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(".gitattributes"), "a.txt filter=x\n").unwrap();
        std::fs::write(repo.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git_cmd(&repo, &global, &["add", "-A"]);
        git_cmd(&repo, &global, &["commit", "-qm", "first"]);
        std::fs::create_dir(repo.join("inner")).unwrap();
        git_cmd(&repo.join("inner"), &global, &["init", "-q"]);
        git_cmd(&repo, &global, &["worktree", "add", "-q", "../linked"]);
        // What an archive could bring along in its `.git`.
        let ran = dir.join("ran");
        let program = format!("sh -c 'touch {}; cat'", ran.display());
        for (key, value) in [
            ("filter.x.clean", program.as_str()),
            ("filter.x.process", program.as_str()),
            ("filter.x.required", "true"),
            ("core.fsmonitor", program.as_str()),
        ] {
            git_cmd(&repo, &global, &["config", key, value]);
        }
        // A repository may name another worktree, or call itself bare, to make a read leave it.
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("secret.txt"), "not the workspace").unwrap();
        git_cmd(
            &repo,
            &global,
            &["config", "core.worktree", elsewhere.to_str().unwrap()],
        );
        git_cmd(&repo, &global, &["config", "core.bare", "true"]);
        let hooked = dir.join("hooked");
        let hook = repo.join(".git/hooks/post-index-change");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", hooked.display())).unwrap();
        std::fs::set_permissions(
            &hook,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();
        std::fs::write(repo.join("a.txt"), "two\n").unwrap();
        std::fs::write(repo.join("new.txt"), "").unwrap();
        std::fs::create_dir_all(repo.join("build/out")).unwrap();
        std::fs::write(repo.join("build/out/x"), "").unwrap();
        // A status that took optional locks would refresh the index; this one must not.
        let index = repo.join(".git/index");
        let before = std::fs::metadata(&index).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));

        let (sessions, state) = sessions();
        let status = status_in(
            &git,
            &repo,
            &StatusQuery {
                repo: Some(repo.display().to_string()),
                session: None,
            },
            &sessions,
        )
        .await
        .unwrap();
        assert!(!ran.exists(), "a program the repository names ran");
        assert!(!hooked.exists(), "an index hook ran");
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(
            status.repo,
            std::fs::canonicalize(&repo).unwrap().display().to_string()
        );
        assert_eq!(
            status.git_dir.as_deref(),
            Some(repo.join(".git").display().to_string().as_str())
        );
        let told: Vec<(&str, ChangeKind)> = status
            .changes
            .iter()
            .map(|change| (change.path.as_str(), change.kind))
            .collect();
        // The repository inside is not told of as new.
        assert_eq!(
            told,
            [
                ("a.txt", ChangeKind::Modified),
                ("new.txt", ChangeKind::Untracked),
                ("build/", ChangeKind::Ignored),
            ]
        );
        assert!(!repo.join(".git/index.lock").exists());
        assert_eq!(
            std::fs::metadata(&index).unwrap().modified().unwrap(),
            before,
            "git refreshed the index"
        );

        // A linked worktree's git folder is in the repository's.
        let linked = git.status(dir.join("linked")).await.unwrap();
        let linked_dir = linked.git_dir.as_deref().map(std::fs::canonicalize);
        assert_eq!(
            linked_dir.transpose().unwrap(),
            Some(std::fs::canonicalize(repo.join(".git/worktrees/linked")).unwrap())
        );

        // A folder inside the repository is not read as it.
        assert_eq!(
            git.status(repo.join("build")).await.unwrap_err().status,
            StatusCode::NOT_FOUND
        );
        std::fs::remove_dir_all(&state).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_workspace_binds_the_repo_and_session_query() {
        let dir = temp_dir("bound");
        let global = dir.join("gitconfig");
        let Some(git) = git_for_tests(&global).await else {
            std::fs::remove_dir_all(dir).unwrap();
            return;
        };
        let repo = dir.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_cmd(&repo, &global, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git_cmd(&repo, &global, &["add", "-A"]);
        git_cmd(&repo, &global, &["commit", "-qm", "first"]);
        std::fs::write(repo.join("a.txt"), "two\n").unwrap();

        let (sessions, state) = sessions();
        let status = status_in(
            &git,
            &repo,
            &StatusQuery {
                repo: Some(repo.display().to_string()),
                session: Some(1),
            },
            &sessions,
        )
        .await
        .unwrap();
        assert_eq!(status.changes.len(), 1);
        assert_eq!(status.changes[0].kind, ChangeKind::Modified);
        // The path asked for is the workspace, so a different one is refused before git runs.
        let problem = status_in(
            &git,
            &repo,
            &StatusQuery {
                repo: Some(dir.display().to_string()),
                session: None,
            },
            &sessions,
        )
        .await
        .unwrap_err();
        assert_eq!(problem.status, StatusCode::NOT_FOUND);

        std::fs::remove_dir_all(&state).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
