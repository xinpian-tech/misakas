//! Read-only browsing of the one workspace, for the local Studio adapter.
//!
//! Studio's Files panel asks `/api/files/roots` for the folders every other is within, and
//! `/api/files/list` for a folder's entries. Meka Studio's own `files.rs` answers with the
//! machine's roots and any absolute path, because signing in to it is the boundary. Misakas has
//! no sign-in and one workspace: the directory its process runs in. Both reads are rooted there
//! and nowhere else, so browsing cannot reach a home folder, another checkout or the rest of the
//! disk.
//!
//! All local sessions share the same root. Studio sends only the path. When a native
//! session is supplied, it must name a visible session. Neither form is authentication.
//!
//! A `path` is absolute, as Meka Studio's schema says. `.` and `..` are resolved before the file
//! system sees them, then the path is canonicalized and must still be inside the workspace.
//! The folder is opened before it is read, and on Linux the opened handle's own path
//! (`/proc/self/fd/N`) is what is checked and what its entries are read through, so a symlink
//! swapped in between resolving and opening cannot lead the listing out. A symlink inside is
//! listed as itself, `kind: "symlink"` with the target as written, but it is never followed out:
//! `target_kind` is told only for a target that resolves inside the workspace, and listing
//! through a link that leaves it is refused.
//!
//! `.misakas` and `.git` are private. They are left out of every listing, and any path through
//! either is refused, even when a client asks to see hidden entries. Other dotfiles are listed
//! with `hidden: true`, as Meka Studio's `Entry` says.
//!
//! The entry and listing fields are Meka Studio's (`Entry`, `Listing`, `Kind`), written as its
//! schema writes them, so its file browser reads them unchanged. `home` is null: this adapter
//! does not expand `~`, because home is outside the workspace. The repo hint names only the current workspace. There are no write endpoints and no raw file
//! reads in this slice; only these two reads are registered. Merge them inside `local_only`,
//! like the rest of the Studio gateway.

use crate::sessions::Sessions;
use axum::{
    Extension, Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs::{self, File, Metadata},
    io,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// The one folder a listing may start from.
const ROOTS: &str = "/api/files/roots";
/// A folder's entries.
const LIST: &str = "/api/files/list";

/// Names the workspace keeps private, at any depth.
const PRIVATE: [&str; 2] = [".misakas", ".git"];

/// This adapter's file reads. Only these two are registered.
pub fn routes() -> Router<Sessions> {
    routes_with(Workspace::current())
}

/// The same routes over an explicit workspace, so tests can browse a scratch folder.
fn routes_with(workspace: Workspace) -> Router<Sessions> {
    Router::new()
        .route(ROOTS, get(roots))
        .route(LIST, get(list))
        .layer(Extension(workspace))
}

/// The folder every browsed path is within, canonicalized once when the routes are built.
#[derive(Clone, Debug)]
struct Workspace {
    /// None where the process has no readable working directory; every request then fails.
    root: Option<PathBuf>,
}

impl Workspace {
    /// The directory the process runs in, its symlinks followed.
    fn current() -> Self {
        let root = std::env::current_dir()
            .ok()
            .and_then(|dir| fs::canonicalize(dir).ok())
            .filter(|dir| dir.is_dir());
        Self { root }
    }

    /// `dir` as the workspace, if it is a folder.
    #[cfg(test)]
    fn at(dir: impl AsRef<Path>) -> io::Result<Self> {
        let root = fs::canonicalize(dir)?;
        if !root.is_dir() {
            return Err(io::Error::from(io::ErrorKind::NotADirectory));
        }
        Ok(Self { root: Some(root) })
    }

    fn root(&self) -> Result<&Path, Problem> {
        self.root
            .as_deref()
            .ok_or_else(|| internal("Misakas does not know its workspace."))
    }
}

/// A request's session, the numeric id the native routes use.
#[derive(Debug, Deserialize)]
struct SessionQuery {
    session: Option<u64>,
}

/// A request's session and the folder to list.
#[derive(Debug, Deserialize)]
struct ListQuery {
    session: Option<u64>,
    path: String,
}

async fn roots(
    State(sessions): State<Sessions>,
    Extension(workspace): Extension<Workspace>,
    query: Result<Query<SessionQuery>, QueryRejection>,
) -> Result<Json<Vec<String>>, Problem> {
    let Query(query) = query.map_err(|_| {
        bad_request("Expected a query with a numeric `session`, as /api/sessions gives it.")
    })?;
    if let Some(id) = query.session {
        ensure_session(&sessions, id)?;
    }
    Ok(Json(roots_in(&workspace)?))
}

async fn list(
    State(sessions): State<Sessions>,
    Extension(workspace): Extension<Workspace>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Listing>, Problem> {
    let Query(query) = query.map_err(|_| {
        bad_request(
            "Expected a query with a numeric `session` and an absolute `path` in the workspace.",
        )
    })?;
    if let Some(id) = query.session {
        ensure_session(&sessions, id)?;
    }
    tokio::task::spawn_blocking(move || list_in(&workspace, &query.path))
        .await
        .map_err(|error| {
            eprintln!("Listing the workspace: {error}");
            internal("Misakas could not list that folder.")
        })?
        .map(Json)
}

/// Whether `id` names a session the server lists. A pending revision is not listed, and neither
/// is an id that never was, so neither may browse the workspace.
fn ensure_session(sessions: &Sessions, id: u64) -> Result<(), Problem> {
    if sessions.list().iter().any(|summary| summary.id == id) {
        Ok(())
    } else {
        Err(not_found("That session is not here."))
    }
}

/// The workspace as the roots Meka Studio's schema describes. Misakas has one, and it is the
/// only folder every other is within.
fn roots_in(workspace: &Workspace) -> Result<Vec<String>, Problem> {
    Ok(vec![shown(workspace.root()?)])
}

/// Lists the folder `asked`, which must be inside the workspace and outside its private folders.
fn list_in(workspace: &Workspace, asked: &str) -> Result<Listing, Problem> {
    let root = workspace.root()?;
    let real = resolve(workspace, asked)?;
    HeldDir::open(root, &real)?.listing(root)
}

/// `asked` as an absolute path with `.` and `..` resolved as written, but not yet looked up.
fn normalize(asked: &str) -> Result<PathBuf, Problem> {
    if asked.contains('\0') {
        return Err(bad_request("A path cannot hold a NUL."));
    }
    let path = Path::new(asked);
    if !path.is_absolute() {
        // `~` is not expanded either: home is outside the one workspace.
        return Err(bad_request(
            "Give an absolute path in the workspace, starting from /.",
        ));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => normalized.push(Component::RootDir),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(name) => normalized.push(name),
            Component::Prefix(_) => {
                return Err(bad_request("That path is not one this system writes."));
            }
        }
    }
    Ok(normalized)
}

/// The folder `asked` names, its symlinks followed, if it is inside the workspace and not in a
/// private folder. The check is made on what was asked and again on where it resolves to, so a
/// lexical `..` and a symlink out are both refused before anything is opened.
fn resolve(workspace: &Workspace, asked: &str) -> Result<PathBuf, Problem> {
    let root = workspace.root()?;
    let normalized = normalize(asked)?;
    check_visible(root, &normalized)?;
    let real = fs::canonicalize(&normalized).map_err(|error| io_problem(&error))?;
    check_visible(root, &real)?;
    Ok(real)
}

/// Whether `path` is inside the workspace and outside its private folders.
fn check_visible(root: &Path, path: &Path) -> Result<(), Problem> {
    if !path.starts_with(root) {
        return Err(refused("That path is outside the workspace."));
    }
    if private_below(root, path) {
        return Err(refused("That folder is private."));
    }
    Ok(())
}

/// Whether a part of `path` below `root` is one of the workspace's private folders.
fn private_below(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rest| {
        rest.components().any(|component| match component {
            Component::Normal(name) => name.to_str().is_some_and(is_private),
            _ => false,
        })
    })
}

fn is_private(name: &str) -> bool {
    PRIVATE.contains(&name)
}

fn shown(path: &Path) -> String {
    path.display().to_string()
}

/// A folder held open, with the path it actually is and the path its entries are read through.
///
/// On Linux the handle is opened and then asked where it is, through `/proc/self/fd`, and that
/// answer is what is checked and read through. A path swapped for a symlink between
/// canonicalizing and opening is therefore seen by the handle, not assumed away, and the
/// directory read is the one that was checked even if its name moves afterwards.
#[derive(Debug)]
struct HeldDir {
    /// The folder the handle holds, as the handle names it.
    path: PathBuf,
    /// Where its entries are read: the handle itself on Linux, else its path.
    entries: PathBuf,
    /// Kept open for as long as the listing is read.
    _handle: File,
}

impl HeldDir {
    fn open(root: &Path, real: &Path) -> Result<Self, Problem> {
        // Opened without blocking, so a named pipe put in the folder's place cannot hold the
        // blocking thread until a writer comes; it is refused below for not being a folder.
        let handle = open_folder(real).map_err(|error| io_problem(&error))?;
        if !handle
            .metadata()
            .map_err(|error| io_problem(&error))?
            .is_dir()
        {
            return Err(bad_request("That path is not a folder."));
        }
        let (path, entries) = opened_paths(&handle, real).map_err(|error| io_problem(&error))?;
        check_visible(root, &path)?;
        Ok(Self {
            path,
            entries,
            _handle: handle,
        })
    }

    /// The entries of the folder, sorted by name, each looked at as itself.
    fn listing(&self, root: &Path) -> Result<Listing, Problem> {
        let mut entries = Vec::new();
        for item in fs::read_dir(&self.entries).map_err(|error| io_problem(&error))? {
            let item = item.map_err(|error| io_problem(&error))?;
            let name = item.file_name();
            // A name that is not text could not be named back in a request.
            let Some(name) = name.to_str() else {
                continue;
            };
            if is_private(name) {
                continue;
            }
            // Gone between reading the folder and looking at it.
            match self.entry(root, name) {
                Ok(Some(entry)) => entries.push(entry),
                Ok(None) => {}
                Err(problem) if problem.status == 404 => {}
                Err(problem) => return Err(problem),
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Listing {
            path: shown(&self.path),
            entries,
            // `~` is not expanded here, and home is outside the workspace.
            home: None,
            // Studio uses this workspace hint to request /api/git/status.
            repo: fs::symlink_metadata(root.join(".git"))
                .ok()
                .filter(|m| m.is_dir() || m.is_file())
                .map(|_| shown(root)),
        })
    }

    /// The entry `name` in the folder, with a symlink reported as itself.
    fn entry(&self, root: &Path, name: &str) -> Result<Option<Entry>, Problem> {
        let path = self.entries.join(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_problem(&error)),
        };
        let kind = kind_of(&metadata.file_type());
        let (target, target_kind) = if kind == Kind::Symlink {
            let target = fs::read_link(&path)
                .ok()
                .map(|target| target.to_string_lossy().into_owned());
            // A target outside the workspace, or in a private folder, is not looked at: its
            // kind is not this adapter's to tell.
            let target_kind = fs::canonicalize(&path)
                .ok()
                .filter(|real| real.starts_with(root) && !private_below(root, real))
                .and_then(|real| fs::metadata(real).ok())
                .map(|metadata| kind_of(&metadata.file_type()));
            (target, target_kind)
        } else {
            (None, None)
        };
        Ok(Some(Entry {
            name: name.to_owned(),
            kind,
            size: metadata.len(),
            modified: metadata.modified().ok().and_then(rfc3339),
            permissions: permissions(&metadata),
            target,
            target_kind,
            hidden: name.starts_with('.'),
        }))
    }
}

/// Opens `real`, following symlinks, without waiting on a named pipe that may have been put in
/// its place. On Linux `O_NONBLOCK` (0o4000) is the same on every supported architecture.
#[cfg(target_os = "linux")]
fn open_folder(real: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_NONBLOCK: i32 = 0o4000;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(real)
}

#[cfg(not(target_os = "linux"))]
fn open_folder(real: &Path) -> io::Result<File> {
    File::open(real)
}

/// Where the opened `handle` actually is, and where its entries are read through.
///
/// Linux names the opened handle itself under `/proc/self/fd`; that is the authoritative path,
/// not the one `real` spelled. Elsewhere the canonical path is used again, as those systems do
/// not offer the handle's own name.
#[cfg(target_os = "linux")]
fn opened_paths(handle: &File, real: &Path) -> io::Result<(PathBuf, PathBuf)> {
    match fs::read_link(format!("/proc/self/fd/{}", handle.as_raw_fd())) {
        Ok(path) => Ok((
            path,
            PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd())),
        )),
        // A system without procfs still browses, by the path it resolved; the handle above
        // remains the folder that was checked where a race is possible.
        Err(_) => {
            let path = fs::canonicalize(real)?;
            Ok((path.clone(), path))
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn opened_paths(_handle: &File, real: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let path = fs::canonicalize(real)?;
    Ok((path.clone(), path))
}

/// What an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    File,
    Folder,
    Symlink,
    Other,
}

fn kind_of(file_type: &fs::FileType) -> Kind {
    if file_type.is_symlink() {
        Kind::Symlink
    } else if file_type.is_dir() {
        Kind::Folder
    } else if file_type.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

/// An entry in a folder, as Meka Studio's `Entry`.
#[derive(Debug, Serialize)]
struct Entry {
    name: String,
    kind: Kind,
    size: u64,
    modified: Option<String>,
    permissions: Option<String>,
    target: Option<String>,
    target_kind: Option<Kind>,
    hidden: bool,
}

/// A folder's entries, as Meka Studio's `Listing`.
#[derive(Debug, Serialize)]
struct Listing {
    path: String,
    entries: Vec<Entry>,
    home: Option<String>,
    repo: Option<String>,
}

/// Its permission bits as `ls` writes them.
#[cfg(unix)]
fn permissions(metadata: &Metadata) -> Option<String> {
    Some(mode_string(metadata.permissions().mode()))
}

#[cfg(not(unix))]
fn permissions(_metadata: &Metadata) -> Option<String> {
    None
}

#[cfg(unix)]
fn mode_string(mode: u32) -> String {
    let bits = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    bits.iter()
        .map(|(bit, letter)| if mode & bit != 0 { *letter } else { '-' })
        .collect()
}

/// When a file was last changed, as RFC 3339 in UTC: the schema's `date-time`.
fn rfc3339(time: SystemTime) -> Option<String> {
    let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let days = i64::try_from(seconds / 86_400).ok()?;
    let of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    ))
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

/// A problem, as Meka Studio's schema answers one.
#[derive(Debug, Serialize)]
struct Problem {
    /// `urn:meka-studio:` and what kind of problem it is.
    #[serde(rename = "type")]
    kind: String,
    /// The kind of problem, in words.
    title: &'static str,
    /// The HTTP status.
    status: u16,
    /// What went wrong this time.
    detail: String,
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = (status, Json(self)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

fn problem(
    status: StatusCode,
    kind: &str,
    title: &'static str,
    detail: impl Into<String>,
) -> Problem {
    Problem {
        kind: format!("urn:meka-studio:{kind}"),
        title,
        status: status.as_u16(),
        detail: detail.into(),
    }
}

fn bad_request(detail: impl Into<String>) -> Problem {
    problem(
        StatusCode::BAD_REQUEST,
        "invalid-request",
        "Invalid request",
        detail,
    )
}

fn not_found(detail: impl Into<String>) -> Problem {
    problem(StatusCode::NOT_FOUND, "not-found", "Not found", detail)
}

fn refused(detail: impl Into<String>) -> Problem {
    problem(StatusCode::FORBIDDEN, "refused", "Not allowed", detail)
}

fn internal(detail: impl Into<String>) -> Problem {
    problem(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "Internal error",
        detail,
    )
}

/// The problem a file system error is answered with. What people can act on is told; the rest
/// is logged, not sent.
fn io_problem(error: &io::Error) -> Problem {
    #[cfg(target_os = "linux")]
    if error.raw_os_error() == Some(ELOOP) {
        return bad_request("That path leads through too many symlinks.");
    }
    match error.kind() {
        io::ErrorKind::NotFound => not_found("That folder is not there."),
        io::ErrorKind::PermissionDenied => refused("Misakas may not read that folder."),
        io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput => {
            bad_request("That path is not a folder.")
        }
        _ => {
            eprintln!("Reading the workspace: {error}");
            internal("Misakas could not read that folder.")
        }
    }
}

/// `ELOOP` on Linux, the ancient `MAXSYMLINKS` error.
#[cfg(target_os = "linux")]
const ELOOP: i32 = 40;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "misakas-studio-files-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn workspace(dir: &Path) -> Workspace {
        Workspace::at(dir).unwrap()
    }

    fn sessions(dir: PathBuf) -> Sessions {
        Sessions::open(
            dir,
            |_| unreachable!("browsing opens no chat"),
            |_, _| Ok(()),
        )
        .unwrap()
    }

    fn names(listing: &Listing) -> Vec<&str> {
        listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }

    #[test]
    fn routes_are_bound_to_the_session_router() {
        let _: Router<Sessions> = routes();
    }

    #[test]
    fn roots_are_the_one_workspace() {
        let base = scratch("roots");
        fs::create_dir(base.join("ws")).unwrap();
        let root = fs::canonicalize(base.join("ws")).unwrap();
        assert_eq!(
            roots_in(&workspace(&root)).unwrap(),
            vec![root.display().to_string()]
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn relative_tilde_outside_and_missing_paths_are_refused() {
        let base = scratch("paths");
        let root = base.join("ws");
        fs::create_dir(&root).unwrap();
        fs::create_dir(base.join("outside")).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let outside = fs::canonicalize(base.join("outside")).unwrap();
        let workspace = workspace(&root);
        let refused = |asked: &str| list_in(&workspace, asked).unwrap_err();

        // Another folder on the machine, however the path is written.
        assert_eq!(refused(outside.to_str().unwrap()).status, 403);
        let up = format!("{}/../outside", root.display());
        assert_eq!(refused(&up).status, 403);
        assert_eq!(
            refused(&outside.join("file.txt").display().to_string()).status,
            403
        );
        // Paths that do not start from the workspace, or are not absolute at all.
        assert_eq!(refused("relative/path").status, 400);
        assert_eq!(refused("~/Cargo.toml").status, 400);
        assert_eq!(refused("").status, 400);
        assert_eq!(refused("bad\0path").status, 400);
        // A folder that is simply not there, and a path that is not a folder.
        assert_eq!(
            refused(&root.join("missing").display().to_string()).status,
            404
        );
        fs::write(root.join("file.txt"), b"x").unwrap();
        assert_eq!(
            refused(&root.join("file.txt").display().to_string()).status,
            400
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_listing_says_what_each_entry_is_and_private_folders_are_left_out() {
        let base = scratch("listing");
        let root = base.join("ws");
        fs::create_dir_all(root.join("inner")).unwrap();
        fs::create_dir_all(root.join(".misakas").join("sessions")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git").join("config"), b"[core]\n").unwrap();
        fs::write(root.join(".misakas").join("summary.json"), b"{}").unwrap();
        fs::write(root.join("a.txt"), b"hello").unwrap();
        fs::write(root.join(".hidden"), b"").unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let workspace = workspace(&root);

        let listing = list_in(&workspace, root.to_str().unwrap()).unwrap();
        assert_eq!(listing.path, root.display().to_string());
        assert_eq!(names(&listing), [".hidden", "a.txt", "inner"]);
        assert_eq!(listing.home, None);
        assert_eq!(listing.repo, Some(shown(&root)));
        assert_eq!(listing.entries[0].kind, Kind::File);
        assert!(listing.entries[0].hidden);
        assert_eq!(listing.entries[1].kind, Kind::File);
        assert_eq!(listing.entries[1].size, 5);
        assert!(!listing.entries[1].hidden);
        assert_eq!(listing.entries[1].permissions.is_some(), cfg!(unix));
        assert!(
            listing.entries[1]
                .modified
                .as_deref()
                .is_some_and(|modified| modified.ends_with('Z'))
        );
        assert_eq!(listing.entries[2].kind, Kind::Folder);

        // The rule holds at any depth, for a private folder or a worktree's `.git` file.
        fs::create_dir_all(root.join("inner").join(".misakas")).unwrap();
        fs::write(
            root.join("inner").join(".git"),
            b"gitdir: ../.git/worktrees/x",
        )
        .unwrap();
        let inner = list_in(&workspace, &root.join("inner").display().to_string()).unwrap();
        assert!(inner.entries.is_empty());
        for private in [".git", ".misakas"] {
            assert_eq!(
                list_in(
                    &workspace,
                    &root.join("inner").join(private).display().to_string()
                )
                .unwrap_err()
                .status,
                403,
                "{private}"
            );
        }

        // `.` is resolved before the file system sees it, and a trailing slash is not a name.
        let dotted = format!("{}/./", root.display());
        assert_eq!(list_in(&workspace, &dotted).unwrap().path, listing.path);

        // Asking for a private folder directly is refused, not merely omitted.
        assert_eq!(
            list_in(&workspace, &root.join(".misakas").display().to_string())
                .unwrap_err()
                .status,
            403
        );
        assert_eq!(
            list_in(&workspace, &root.join(".git").display().to_string())
                .unwrap_err()
                .status,
            403
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_listed_as_itself_and_never_followed_out() {
        let base = scratch("symlinks");
        let root = base.join("ws");
        fs::create_dir_all(root.join("inner")).unwrap();
        fs::create_dir_all(root.join(".misakas")).unwrap();
        fs::create_dir(base.join("outside")).unwrap();
        fs::write(root.join("target.txt"), b"inside").unwrap();
        fs::write(base.join("outside").join("secret.txt"), b"outside").unwrap();
        std::os::unix::fs::symlink("target.txt", root.join("link")).unwrap();
        std::os::unix::fs::symlink(base.join("outside").join("secret.txt"), root.join("escape"))
            .unwrap();
        std::os::unix::fs::symlink(base.join("outside"), root.join("escape_dir")).unwrap();
        std::os::unix::fs::symlink(".misakas", root.join("private")).unwrap();
        std::os::unix::fs::symlink("inner", root.join("inner-link")).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let workspace = workspace(&root);

        let listing = list_in(&workspace, root.to_str().unwrap()).unwrap();
        let find = |name: &str| {
            listing
                .entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap()
        };
        let link = find("link");
        assert_eq!(link.kind, Kind::Symlink);
        assert_eq!(link.target.as_deref(), Some("target.txt"));
        assert_eq!(link.target_kind, Some(Kind::File));
        // A target outside, or in a private folder, is not looked at.
        assert_eq!(find("escape").kind, Kind::Symlink);
        assert_eq!(find("escape").target_kind, None);
        assert_eq!(find("escape_dir").target_kind, None);
        assert_eq!(find("private").target_kind, None);

        // A link that stays inside is browsed through; one that leaves is not.
        let inner = list_in(&workspace, &root.join("inner-link").display().to_string()).unwrap();
        assert_eq!(inner.path, root.join("inner").display().to_string());
        assert!(inner.entries.is_empty());
        for leaving in ["escape", "escape_dir", "private"] {
            assert_eq!(
                list_in(&workspace, &root.join(leaving).display().to_string())
                    .unwrap_err()
                    .status,
                403,
                "{leaving}"
            );
        }
        // A link to a file is not a folder to list.
        assert_eq!(
            list_in(&workspace, &root.join("link").display().to_string())
                .unwrap_err()
                .status,
            400
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn entries_are_read_through_the_opened_folder_not_its_path() {
        let base = scratch("handle");
        let root = base.join("ws");
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir").join("before.txt"), b"before").unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let opened = root.join("dir");
        let held = HeldDir::open(&root, &opened).unwrap();

        // The path is taken by another folder after the handle was opened. The listing still
        // reads the folder the handle holds, so a swap cannot substitute another directory.
        fs::rename(&opened, root.join("moved")).unwrap();
        fs::create_dir(&opened).unwrap();
        fs::write(opened.join("after.txt"), b"after").unwrap();
        let listing = held.listing(&root).unwrap();
        assert_eq!(names(&listing), ["before.txt"]);
        assert_eq!(listing.path, opened.display().to_string());

        // A handle that does not hold a folder inside the workspace is refused.
        fs::create_dir(base.join("outside")).unwrap();
        let outside = fs::canonicalize(base.join("outside")).unwrap();
        assert_eq!(HeldDir::open(&root, &outside).unwrap_err().status, 403);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn only_visible_native_sessions_may_browse_the_workspace() {
        let base = scratch("sessions");
        fs::create_dir_all(base.join("sessions").join("2")).unwrap();
        // A revision is hidden until its submission lands.
        fs::write(base.join("sessions").join("2").join("pending"), b"{}").unwrap();
        let sessions = sessions(base.clone());
        assert!(ensure_session(&sessions, 1).is_ok());
        for id in [0, 2, 3, 999, u64::MAX] {
            let problem = ensure_session(&sessions, id).unwrap_err();
            assert_eq!(problem.status, 404, "{id}");
            assert_eq!(problem.kind, "urn:meka-studio:not-found", "{id}");
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn times_and_modes_are_written_as_the_schema_reads_them() {
        assert_eq!(rfc3339(UNIX_EPOCH).unwrap(), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(86_400)).unwrap(),
            "1970-01-02T00:00:00Z"
        );
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_700_000_000)).unwrap(),
            "2023-11-14T22:13:20Z"
        );
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_709_164_800)).unwrap(),
            "2024-02-29T00:00:00Z"
        );
        assert_eq!(rfc3339(UNIX_EPOCH - Duration::from_secs(1)), None);
        #[cfg(unix)]
        {
            assert_eq!(mode_string(0o754), "rwxr-xr--");
            assert_eq!(mode_string(0o600), "rw-------");
            assert_eq!(mode_string(0o000), "---------");
        }
    }

    /// Answers a request through a served router: the routes and the state they need are what
    /// this covers, and no HTTP client is a dependency.
    async fn request(
        addr: std::net::SocketAddr,
        method: &str,
        target: &str,
    ) -> (u16, String, Vec<u8>) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
             Content-Length: 0\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let split = bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let head = String::from_utf8_lossy(&bytes[..split]).into_owned();
        let status = head
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let content_type = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-type")
                    .then(|| value.trim().to_owned())
            })
            .unwrap_or_default();
        (status, content_type, bytes[split + 4..].to_vec())
    }

    fn encoded(path: &Path) -> String {
        path.to_str()
            .unwrap()
            .bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~')
                {
                    char::from(byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect()
    }

    fn json(bytes: &[u8]) -> serde_json::Value {
        serde_json::from_slice(bytes).unwrap()
    }

    #[tokio::test]
    async fn the_routes_list_the_workspace_and_refuse_everything_else() {
        let base = scratch("http");
        let root = base.join("ws");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".misakas")).unwrap();
        fs::write(root.join(".git").join("config"), b"").unwrap();
        fs::write(root.join(".misakas").join("summary.json"), b"{}").unwrap();
        fs::write(root.join("a.txt"), b"hello").unwrap();
        let root = fs::canonicalize(&root).unwrap();
        fs::create_dir(base.join("outside")).unwrap();
        let outside = fs::canonicalize(base.join("outside")).unwrap();

        let sessions = sessions(base.join("state"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = routes_with(workspace(&root)).with_state(sessions);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (status, content_type, body) = request(addr, "GET", "/api/files/roots").await;
        assert_eq!(status, 200);
        assert_eq!(content_type, "application/json");
        assert_eq!(json(&body), serde_json::json!([root.display().to_string()]));

        let list = format!("/api/files/list?path={}", encoded(&root));
        let (status, content_type, body) = request(addr, "GET", &list).await;
        assert_eq!(status, 200);
        assert_eq!(content_type, "application/json");
        let listing = json(&body);
        assert_eq!(listing["path"], root.display().to_string());
        assert_eq!(listing["entries"][0]["name"], "a.txt");
        assert_eq!(listing["entries"][0]["kind"], "file");
        assert_eq!(listing["entries"][0]["size"], 5);
        assert_eq!(listing["entries"].as_array().unwrap().len(), 1);
        assert_eq!(listing["home"], serde_json::Value::Null);
        assert_eq!(listing["repo"], shown(&root));

        // A session that is not there, and a query that names none.
        let cases = [
            (
                format!("/api/files/list?session=999&path={}", encoded(&root)),
                404,
                "urn:meka-studio:not-found",
            ),
            (
                format!(
                    "/api/files/list?session=not-a-number&path={}",
                    encoded(&root)
                ),
                400,
                "urn:meka-studio:invalid-request",
            ),
            (
                "/api/files/roots?session=999".to_owned(),
                404,
                "urn:meka-studio:not-found",
            ),
            (
                "/api/files/roots?session=not-a-number".to_owned(),
                400,
                "urn:meka-studio:invalid-request",
            ),
            (
                format!("/api/files/list?session=1&path={}", encoded(&outside)),
                403,
                "urn:meka-studio:refused",
            ),
            (
                format!(
                    "/api/files/list?session=1&path={}",
                    encoded(&root.join(".misakas"))
                ),
                403,
                "urn:meka-studio:refused",
            ),
        ];
        for (target, expected, kind) in cases {
            let (status, content_type, body) = request(addr, "GET", &target).await;
            assert_eq!(status, expected, "{target}");
            assert_eq!(content_type, "application/problem+json", "{target}");
            let problem = json(&body);
            assert_eq!(problem["type"], kind, "{target}");
            assert_eq!(problem["status"], expected, "{target}");
            assert!(problem["title"].is_string(), "{target}");
            assert!(problem["detail"].is_string(), "{target}");
        }

        // No write or raw reads exist in this slice: not registered at all, and listing is GET
        // only.
        let raw = format!(
            "/api/files/raw?session=1&path={}",
            encoded(&root.join("a.txt"))
        );
        for (method, target, expected) in [
            ("GET", raw.as_str(), 404),
            ("POST", "/api/files/text", 404),
            ("POST", "/api/files/delete", 404),
            ("POST", list.as_str(), 405),
        ] {
            let (status, _, _) = request(addr, method, target).await;
            assert_eq!(status, expected, "{method} {target}");
        }
        fs::remove_dir_all(base).unwrap();
    }
}
