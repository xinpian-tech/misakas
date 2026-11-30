//! A Studio page's one stream of feeds, carrying every Meka feed it follows.
//!
//! This is the first slice of Meka Studio's gateway feed multiplexer, ported from its `feeds.rs`.
//! Over HTTP/1.1, which the desktop app always speaks, a browser holds about six connections to a
//! server, so a page holding one for each feed, as for an agent's many sub-agents, would leave
//! none for its other requests. The page opens one stream, which names itself first, then asks
//! for each feed under a key of its own and lets it go by that key.
//!
//! Every line the stream carries is `data: <key> <line>`, a line of that feed's own event stream
//! as it came, so the page hands each feed on as a stream of its own. The key `!` carries what the
//! stream says of the feeds: `opened <stream>`, `started <key>`, `ended <key>`, and
//! `failed <key> <status> <retry-after seconds, or -> <problem>`. A feed this adapter can carry
//! would say `started` before its lines and `ended` when it stops; this slice carries none, so it
//! says `opened` and `failed` only.
//!
//! Misakas is a single-user loopback adapter with no Meka agent service behind it, so neither
//! Meka's server feed (`/v1/feed`) nor its session feeds (`/v1/sessions/{id}/feed`) can be
//! carried, and there is no folder watching yet. Rather than inventing Meka feed events, a follow
//! of one of those is taken and then refused on its stream with a `404` `feed-unavailable`
//! problem. That is the status Studio's clients stop at: `ServerFeed` and the session controller
//! both give up on 404 instead of retrying forever, and `FeedChannel` only treats a 404 on the
//! *request* as the stream ending, so the refusal must come from the stream itself. The
//! multiplexer around it — names, keys, replacement, bounds and cleanup — is real, and a later
//! slice answers for the feeds it can carry in [`refusal`]. A device saving data asks for its
//! feed lines to be batched; this slice has no feed lines, so its control lines and keep-alives
//! go at once.

use crate::sessions::Sessions;
use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, hash_map::RandomState},
    convert::Infallible,
    hash::{BuildHasher, Hash, Hasher},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::AbortHandle,
};
use tokio_stream::wrappers::ReceiverStream;

/// The most streams that may be open at once. The adapter is single-user, so this is a process
/// bound, not a per-sign-in one; a page needs one stream and a browser's tabs share it.
const MAX_STREAMS: usize = 32;

/// The most feeds one stream follows at once.
const MAX_FOLLOWED: usize = 64;

/// The most folders one follow may name, as Meka Studio's own folder watching allows.
const MAX_FOLDERS: usize = 64;

/// The longest key a feed is followed under.
const MAX_KEY: usize = 64;

/// How often an idle stream sends a comment, so proxies keep it open.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// What a page told to try again after, when too many streams are open.
const STREAM_RETRY_AFTER: u64 = 5;

/// The most a follow request may be. A follow is a path, a cursor and at most [`MAX_FOLDERS`]
/// folder paths; the app's own limit is the same.
const MAX_BODY_BYTES: usize = 128 * 1024;

/// The most lines one stream holds for its page before a slow page holds up the feeds.
const OUT_BUFFER: usize = 64;

/// The most writes the HTTP body holds before a slow page holds up the stream.
const BODY_BUFFER: usize = 16;

/// Meka's server feed, the other feed path a page may name.
const SERVER_FEED: &str = "/v1/feed";

/// What a page asks its stream to follow.
// `attend` and `focused` belong to Studio's follow body, but this slice carries no feed that
// would use them; they are kept so its requests deserialize.
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Follow {
    /// Meka's feed at `path`, its server feed `/v1/feed` or a session's
    /// `/v1/sessions/{id}/feed`, from `cursor`, as `Last-Event-ID` resumes it.
    Feed {
        path: String,
        #[serde(default)]
        cursor: Option<String>,
        /// Whether the page answers the session's prompts, as Meka's `attend` asks.
        #[serde(default)]
        attend: Option<bool>,
        /// Whether the page is in front, alerting of finished turns itself; for the server feed.
        #[serde(default)]
        focused: bool,
    },
    /// Changes to folders, at most [`MAX_FOLDERS`].
    Folders { paths: Vec<String> },
}

/// Every page's stream, by its name.
#[derive(Debug, Default)]
struct Feeds {
    streams: Mutex<HashMap<String, Arc<Stream>>>,
}

/// A page's stream: what it follows, and where its lines go.
#[derive(Debug)]
struct Stream {
    out: mpsc::Sender<Out>,
    follows: Mutex<HashMap<String, (u64, AbortHandle)>>,
    next: AtomicU64,
}

/// What goes out on a stream: one or more whole event-stream frames.
#[derive(Debug)]
struct Out {
    text: String,
}

impl Feeds {
    /// Opens a stream: its name, and what it is to carry.
    fn open(&self) -> Result<(String, mpsc::Receiver<Out>), Failure> {
        let mut streams = self.streams.lock().unwrap_or_else(PoisonError::into_inner);
        if streams.len() >= MAX_STREAMS {
            return Err(too_many(STREAM_RETRY_AFTER));
        }
        let name = stream_name();
        let (out, receiver) = mpsc::channel(OUT_BUFFER);
        streams.insert(
            name.clone(),
            Arc::new(Stream {
                out,
                follows: Mutex::new(HashMap::new()),
                next: AtomicU64::new(0),
            }),
        );
        Ok((name, receiver))
    }

    /// The stream `name`, or a problem saying no stream is open by that name.
    fn find(&self, name: &str) -> Result<Arc<Stream>, Failure> {
        self.streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
            .ok_or_else(|| not_found("no such stream is open"))
    }

    /// Closes the stream `name`, letting go of all it follows.
    fn close(&self, name: &str) {
        let stream = self
            .streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
        if let Some(stream) = stream {
            for (_, (_, task)) in stream.follows().drain() {
                task.abort();
            }
        }
    }
}

impl Stream {
    fn follows(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u64, AbortHandle)>> {
        self.follows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follows `follow` under `key`, in place of what that key followed.
    fn follow(self: &Arc<Self>, key: &str, follow: Follow) -> Result<(), Failure> {
        check_key(key)?;
        check_follow(&follow)?;
        let mut follows = self.follows();
        if !follows.contains_key(key) && follows.len() >= MAX_FOLLOWED {
            return Err(bad_request(format!(
                "a stream follows at most {MAX_FOLLOWED} feeds at once"
            )));
        }
        let generation = self.next.fetch_add(1, Ordering::Relaxed);
        let following = Following {
            stream: Arc::clone(self),
            key: key.to_owned(),
            generation,
        };
        // The task waits until its generation is in the map, so a prompt refusal cannot be
        // looked up as some earlier follow's line before this one replaces it.
        let (start, ready) = oneshot::channel();
        let task = tokio::spawn(async move {
            if ready.await.is_err() {
                return;
            }
            following.refuse(&follow).await;
            following.done();
        });
        let replaced = follows.insert(key.to_owned(), (generation, task.abort_handle()));
        drop(follows);
        let _ = start.send(());
        if let Some((_, replaced)) = replaced {
            replaced.abort();
        }
        Ok(())
    }

    /// Lets go of what `key` follows.
    fn unfollow(&self, key: &str) {
        if let Some((_, task)) = self.follows().remove(key) {
            task.abort();
        }
    }
}

/// A feed followed on a stream, under its key, until the page lets it go or follows another
/// there.
struct Following {
    stream: Arc<Stream>,
    key: String,
    generation: u64,
}

impl Following {
    /// Whether the key still follows this, in `follows`.
    fn is_current(&self, follows: &HashMap<String, (u64, AbortHandle)>) -> bool {
        follows
            .get(&self.key)
            .is_some_and(|(at, _)| *at == self.generation)
    }

    /// Sends `out`; whether the page is still there and still follows this.
    async fn send(&self, out: Out) -> bool {
        let Ok(permit) = self.stream.out.reserve().await else {
            return false;
        };
        // Looked at as it is sent, so nothing of a feed let go of comes after the page let it go
        // or after what followed it under its key started, however late its task stops.
        let follows = self.stream.follows();
        if !self.is_current(&follows) {
            return false;
        }
        permit.send(out);
        true
    }

    /// Says `what` of the feed; whether to go on.
    async fn say(&self, what: &str) -> bool {
        self.send(Out {
            text: format!("data: ! {what}\n\n"),
        })
        .await
    }

    /// Refuses `follow` on its stream, as this adapter cannot carry it.
    async fn refuse(&self, follow: &Follow) {
        let failure = refusal(follow);
        let retry = failure
            .retry_after
            .map_or_else(|| "-".to_owned(), |seconds| seconds.to_string());
        self.say(&format!(
            "failed {} {} {retry} {}",
            self.key,
            failure.status.as_u16(),
            failure.body()
        ))
        .await;
    }

    /// Forgets the key if it still holds this follow and not what replaced it.
    fn done(&self) {
        let mut follows = self.stream.follows();
        if self.is_current(&follows) {
            follows.remove(&self.key);
        }
    }
}

/// Why this adapter cannot follow `follow` yet. One place for a later slice to answer for the
/// feeds it implements; today it refuses every follow without inventing feed events.
fn refusal(follow: &Follow) -> Failure {
    match follow {
        Follow::Feed { path, .. } if path == SERVER_FEED => {
            unavailable("Misakas does not provide Meka's server feed (/v1/feed).")
        }
        Follow::Feed { .. } => {
            unavailable("Misakas does not provide Meka's session feeds (/v1/sessions/{id}/feed).")
        }
        Follow::Folders { .. } => unavailable("Misakas does not watch folders for Studio."),
    }
}

/// A key is 1 to [`MAX_KEY`] letters, digits, dots, colons, dashes or underscores, as the page
/// writes one.
fn check_key(key: &str) -> Result<(), Failure> {
    if key.is_empty()
        || key.len() > MAX_KEY
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
    {
        return Err(bad_request(format!(
            "a key is 1 to {MAX_KEY} letters, digits, dots, colons, dashes or underscores"
        )));
    }
    Ok(())
}

/// A follow names one of Meka's feeds, or a bounded set of folders.
fn check_follow(follow: &Follow) -> Result<(), Failure> {
    match follow {
        Follow::Feed { path, cursor, .. } => {
            if session_of(path).is_none() && path != SERVER_FEED {
                return Err(bad_request("a feed is /v1/feed or /v1/sessions/{id}/feed"));
            }
            if let Some(cursor) = cursor
                && HeaderValue::from_str(cursor).is_err()
            {
                return Err(bad_request("a cursor is the id of an event the feed sent"));
            }
        }
        Follow::Folders { paths } if paths.len() > MAX_FOLDERS => {
            return Err(bad_request(format!(
                "follow at most {MAX_FOLDERS} folders at once"
            )));
        }
        Follow::Folders { .. } => {}
    }
    Ok(())
}

/// The session whose feed `path` is, if it is a session's feed.
fn session_of(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/v1/sessions/")?.strip_suffix("/feed")?;
    (!id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
    .then_some(id)
}

/// An opaque stream name. The adapter is single-user loopback, so this only has to be unique and
/// hard to guess by accident, not to stand against an attacker already able to call the API.
fn stream_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut first = RandomState::new().build_hasher();
    NEXT.fetch_add(1, Ordering::Relaxed).hash(&mut first);
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .hash(&mut first);
    std::process::id().hash(&mut first);
    let mut second = RandomState::new().build_hasher();
    b"misakas-studio-feeds".hash(&mut second);
    format!("{:016x}{:016x}", first.finish(), second.finish())
}

/// The Studio gateway's feed routes.
pub fn routes() -> Router<Sessions> {
    Router::new()
        .route("/api/feeds", get(open))
        .route("/api/feeds/{stream}/{key}", put(follow).delete(unfollow))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(Extension(Arc::new(Feeds::default())))
}

/// Opens a page's stream. Its first line names it, then it says what each follow does.
async fn open(
    State(_sessions): State<Sessions>,
    Extension(feeds): Extension<Arc<Feeds>>,
) -> Response {
    open_stream(&feeds)
}

/// Follows a feed on `stream` under `key`, in place of what that key followed. How it goes is
/// said on the stream, not here: a 404 for the stream is what makes the page open another and
/// move the follow, so a feed this adapter cannot carry is refused with a `failed` line instead.
async fn follow(
    State(_sessions): State<Sessions>,
    Extension(feeds): Extension<Arc<Feeds>>,
    Path((stream, key)): Path<(String, String)>,
    body: Result<Json<Follow>, JsonRejection>,
) -> Result<StatusCode, Failure> {
    let Json(follow) = body.map_err(refused_body)?;
    follow_on(&feeds, &stream, &key, follow)
}

/// Lets go of what `key` follows on `stream`.
async fn unfollow(
    State(_sessions): State<Sessions>,
    Extension(feeds): Extension<Arc<Feeds>>,
    Path((stream, key)): Path<(String, String)>,
) -> Result<StatusCode, Failure> {
    feeds.find(&stream)?.unfollow(&key);
    Ok(StatusCode::NO_CONTENT)
}

fn follow_on(
    feeds: &Feeds,
    stream: &str,
    key: &str,
    follow: Follow,
) -> Result<StatusCode, Failure> {
    feeds.find(stream)?.follow(key, follow)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The answer for a follow body that is not JSON, too large, or not a follow.
fn refused_body(rejection: JsonRejection) -> Failure {
    match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => Failure::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request-too-large",
            "Request too large",
            format!("a follow is at most {MAX_BODY_BYTES} bytes"),
        ),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => Failure::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
            "Unsupported media type",
            "a follow is JSON",
        ),
        _ => bad_request(
            "a follow is {\"kind\":\"feed\",\"path\":\"/v1/feed\"} or {\"kind\":\"folders\",\"paths\":[\"/w\"]}",
        ),
    }
}

/// Opens a stream in `feeds` and returns its response body, written until the page leaves.
fn open_stream(feeds: &Arc<Feeds>) -> Response {
    let (name, receiver) = match feeds.open() {
        Ok(opened) => opened,
        Err(failure) => return failure.into_response(),
    };
    let (sender, body) = mpsc::channel(BODY_BUFFER);
    serve(Arc::clone(feeds), name, receiver, sender, KEEP_ALIVE);
    let mut response = Response::new(Body::from_stream(ReceiverStream::new(body)));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    // Proxies that buffer, such as nginx, are told not to.
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}

/// Writes the stream `name` from `receiver` to `sender` until either side lets go, and closes it
/// however that happened.
fn serve(
    feeds: Arc<Feeds>,
    name: String,
    receiver: mpsc::Receiver<Out>,
    sender: mpsc::Sender<Result<Bytes, Infallible>>,
    keep_alive: Duration,
) {
    tokio::spawn(async move {
        let opened = Open { feeds, name };
        write(&opened.name, receiver, sender, keep_alive).await;
    });
}

/// A stream in the registry, closed when the task that writes it ends, however it ends.
struct Open {
    feeds: Arc<Feeds>,
    name: String,
}

impl Drop for Open {
    fn drop(&mut self) {
        self.feeds.close(&self.name);
    }
}

/// Writes a page's stream from `receiver` to `sender` until either end stops: its name first, a
/// comment whenever it has been idle, and nothing held back longer than the buffer allows.
async fn write(
    name: &str,
    mut receiver: mpsc::Receiver<Out>,
    sender: mpsc::Sender<Result<Bytes, Infallible>>,
    keep_alive: Duration,
) {
    let mut pending = format!("data: ! opened {name}\n\n");
    let mut idle = tokio::time::interval(keep_alive);
    idle.reset();
    loop {
        if !pending.is_empty() {
            let out = std::mem::take(&mut pending);
            if sender.send(Ok(Bytes::from(out))).await.is_err() {
                return;
            }
            idle.reset();
        }
        tokio::select! {
            out = receiver.recv() => match out {
                Some(out) => pending.push_str(&out.text),
                None => return,
            },
            _ = idle.tick() => pending.push_str(": \n\n"),
            // The page leaving ends the stream at once, rather than at its next write.
            () = sender.closed() => return,
        }
    }
}

/// A problem, as the API answers it: RFC 9457 problem details, shaped as Meka Studio's.
#[derive(Debug)]
struct Failure {
    status: StatusCode,
    kind: &'static str,
    title: &'static str,
    detail: String,
    retry_after: Option<u64>,
}

impl Failure {
    fn new(
        status: StatusCode,
        kind: &'static str,
        title: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            status,
            kind,
            title,
            detail: detail.into(),
            retry_after: None,
        }
    }

    /// The problem as the stream and the body carry it.
    fn body(&self) -> Value {
        json!({
            "type": format!("urn:meka-studio:{}", self.kind),
            "title": self.title,
            "status": self.status.as_u16(),
            "detail": self.detail,
        })
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(self.body())).into_response();
        if let Some(seconds) = self.retry_after
            && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

fn bad_request(detail: impl Into<String>) -> Failure {
    Failure::new(
        StatusCode::BAD_REQUEST,
        "invalid-request",
        "Invalid request",
        detail,
    )
}

fn not_found(detail: impl Into<String>) -> Failure {
    Failure::new(StatusCode::NOT_FOUND, "not-found", "Not found", detail)
}

fn unavailable(detail: impl Into<String>) -> Failure {
    Failure::new(
        StatusCode::NOT_FOUND,
        "feed-unavailable",
        "Feed unavailable",
        detail,
    )
}

fn too_many(seconds: u64) -> Failure {
    let mut failure = Failure::new(
        StatusCode::TOO_MANY_REQUESTS,
        "rate-limited",
        "Too many streams",
        format!("Too many feed streams are open at once. Try again in {seconds} seconds."),
    );
    failure.retry_after = Some(seconds);
    failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;
    use tokio_stream::StreamExt;

    const WAIT: Duration = Duration::from_secs(2);

    fn feed(path: &str) -> Follow {
        Follow::Feed {
            path: path.to_owned(),
            cursor: None,
            attend: None,
            focused: false,
        }
    }

    /// Reads one frame the writer sent.
    async fn frame(body: &mut mpsc::Receiver<Result<Bytes, Infallible>>) -> String {
        let bytes = body.recv().await.expect("a frame").expect("a frame");
        String::from_utf8(bytes.to_vec()).expect("UTF-8")
    }

    /// Waits for `done`, as a task or the writer does its work after a frame was read.
    async fn eventually(mut done: impl FnMut() -> bool) {
        timeout(WAIT, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the change came");
    }

    #[test]
    fn the_routes_are_the_studio_feed_contract() {
        let _: Router<Sessions> = routes();
    }

    #[tokio::test]
    async fn a_stream_names_itself_first_and_keeps_itself_open() {
        let feeds = Arc::new(Feeds::default());
        let (name, receiver) = feeds.open().unwrap();
        assert_eq!(name.len(), 32);
        let (sender, mut body) = mpsc::channel(8);
        serve(
            Arc::clone(&feeds),
            name.clone(),
            receiver,
            sender,
            Duration::from_millis(10),
        );
        assert_eq!(frame(&mut body).await, format!("data: ! opened {name}\n\n"));
        assert_eq!(frame(&mut body).await, ": \n\n");
        // Another page gets a stream of its own.
        let (other, _receiver) = feeds.open().unwrap();
        assert_ne!(other, name);
        // The page leaving closes the stream and frees its place.
        drop(body);
        eventually(|| feeds.find(&name).is_err()).await;
        assert!(feeds.open().is_ok());
    }

    #[tokio::test]
    async fn the_response_is_an_event_stream_that_closes_when_the_page_leaves() {
        let feeds = Arc::new(Feeds::default());
        let response = open_stream(&feeds);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-cache, no-transform"
        );
        assert_eq!(
            response.headers()[HeaderName::from_static("x-accel-buffering")],
            "no"
        );
        let mut body = response.into_body().into_data_stream();
        let first = timeout(WAIT, body.next()).await.unwrap().unwrap().unwrap();
        let first = String::from_utf8(first.to_vec()).unwrap();
        let name = first
            .strip_prefix("data: ! opened ")
            .expect("the stream names itself first")
            .trim_end();
        assert!(feeds.find(name).is_ok());
        drop(body);
        eventually(|| feeds.find(name).is_err()).await;
    }

    #[tokio::test]
    async fn the_page_leaving_lets_go_of_what_it_followed() {
        let feeds = Arc::new(Feeds::default());
        let (name, receiver) = feeds.open().unwrap();
        let stream = feeds.find(&name).unwrap();
        let held = tokio::spawn(std::future::pending::<()>());
        stream
            .follows()
            .insert("held".into(), (0, held.abort_handle()));
        let (sender, body) = mpsc::channel(8);
        serve(
            Arc::clone(&feeds),
            name.clone(),
            receiver,
            sender,
            KEEP_ALIVE,
        );
        let mut body = body;
        assert!(frame(&mut body).await.starts_with("data: ! opened "));
        drop(body);
        eventually(|| feeds.find(&name).is_err()).await;
        assert!(
            timeout(WAIT, held)
                .await
                .unwrap()
                .unwrap_err()
                .is_cancelled()
        );
    }

    #[tokio::test]
    async fn closing_a_stream_ends_its_response_cleanly() {
        let feeds = Arc::new(Feeds::default());
        let (name, receiver) = feeds.open().unwrap();
        let (sender, mut body) = mpsc::channel(8);
        serve(
            Arc::clone(&feeds),
            name.clone(),
            receiver,
            sender,
            KEEP_ALIVE,
        );
        assert!(frame(&mut body).await.starts_with("data: ! opened "));
        feeds.close(&name);
        assert_eq!(timeout(WAIT, body.recv()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn streams_are_bounded() {
        let feeds = Arc::new(Feeds::default());
        let mut opened = Vec::new();
        for _ in 0..MAX_STREAMS {
            opened.push(feeds.open().unwrap());
        }
        let failure = feeds.open().unwrap_err();
        assert_eq!(failure.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(failure.retry_after, Some(STREAM_RETRY_AFTER));
        assert_eq!(failure.body()["type"], "urn:meka-studio:rate-limited");

        let response = open_stream(&feeds);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "5");
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let problem: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["status"], 429);

        // Closing a stream frees its place.
        let (first, _receiver) = opened.remove(0);
        feeds.close(&first);
        assert!(feeds.open().is_ok());
        for (name, _receiver) in &opened {
            feeds.close(name);
        }
    }

    #[tokio::test]
    async fn a_stream_follows_at_most_sixty_four_feeds() {
        let feeds = Arc::new(Feeds::default());
        let (name, _receiver) = feeds.open().unwrap();
        let stream = feeds.find(&name).unwrap();
        let mut held = Vec::new();
        for index in 0..MAX_FOLLOWED {
            let task = tokio::spawn(std::future::pending::<()>());
            stream
                .follows()
                .insert(format!("k{index}"), (index as u64, task.abort_handle()));
            held.push(task);
        }
        let failure = stream.follow("past", feed(SERVER_FEED)).unwrap_err();
        assert_eq!(failure.status, StatusCode::BAD_REQUEST);
        assert!(failure.detail.contains("at most 64"), "{}", failure.detail);
        // Following an existing key replaces it rather than adding another.
        stream.follow("k0", feed(SERVER_FEED)).unwrap();
        eventually(|| !stream.follows().contains_key("k0")).await;
        for task in held {
            task.abort();
        }
    }

    #[test]
    fn keys_are_short_and_plain() {
        for key in ["f1", "s1.0", "a:b-c_d", "A0", "_.-:"] {
            assert!(check_key(key).is_ok(), "{key}");
        }
        let long = "a".repeat(MAX_KEY + 1);
        for key in ["", "a b", "a/b", "a#b", "é", long.as_str()] {
            let failure = check_key(key).unwrap_err();
            assert_eq!(failure.status, StatusCode::BAD_REQUEST, "{key}");
        }
    }

    #[test]
    fn only_meka_feeds_are_followed() {
        assert_eq!(session_of("/v1/sessions/0a-1b/feed"), Some("0a-1b"));
        for path in [
            "/v1/sessions//feed",
            "/v1/sessions/a/b/feed",
            "/v1/sessions/../feed",
            "/v1/sessions/a%2Fb/feed",
            "/v1/sessions/a/turns",
            "/v1/feed/extra",
            "",
        ] {
            assert_eq!(session_of(path), None, "{path}");
            assert_eq!(
                check_follow(&feed(path)).unwrap_err().status,
                StatusCode::BAD_REQUEST,
                "{path}"
            );
        }
        assert!(check_follow(&feed(SERVER_FEED)).is_ok());
        assert!(check_follow(&feed("/v1/sessions/0a-1b/feed")).is_ok());
        // A cursor is a header's value, and at most 64 folders are watched at once.
        let cursor = Follow::Feed {
            path: SERVER_FEED.into(),
            cursor: Some("4\n1".into()),
            attend: None,
            focused: false,
        };
        assert_eq!(
            check_follow(&cursor).unwrap_err().status,
            StatusCode::BAD_REQUEST
        );
        let too_many = Follow::Folders {
            paths: vec!["/w".into(); MAX_FOLDERS + 1],
        };
        assert_eq!(
            check_follow(&too_many).unwrap_err().status,
            StatusCode::BAD_REQUEST
        );
        let most = Follow::Folders {
            paths: vec!["/w".into(); MAX_FOLDERS],
        };
        assert!(check_follow(&most).is_ok());
    }

    #[test]
    fn a_follow_body_names_a_feed_or_folders() {
        for body in [
            json!({"kind": "feed", "path": "/v1/feed"}),
            json!({"kind": "feed", "path": "/v1/sessions/a/feed", "cursor": "4", "attend": true}),
            json!({"kind": "folders", "paths": ["/w"]}),
        ] {
            assert!(
                serde_json::from_value::<Follow>(body.clone()).is_ok(),
                "{body}"
            );
        }
        for body in [
            json!({"kind": "turn", "path": "/v1/feed"}),
            json!({"kind": "feed"}),
            json!({"kind": "folders"}),
        ] {
            assert!(
                serde_json::from_value::<Follow>(body.clone()).is_err(),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn following_needs_an_open_stream() {
        let feeds = Feeds::default();
        let failure = follow_on(&feeds, "missing", "f1", feed(SERVER_FEED)).unwrap_err();
        assert_eq!(failure.status, StatusCode::NOT_FOUND);
        assert_eq!(failure.body()["type"], "urn:meka-studio:not-found");
        let (name, _receiver) = feeds.open().unwrap();
        assert_eq!(
            follow_on(&feeds, &name, "f1", feed(SERVER_FEED)).unwrap(),
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn a_feed_this_adapter_cannot_serve_fails_on_its_stream() {
        let feeds = Arc::new(Feeds::default());
        let (name, receiver) = feeds.open().unwrap();
        let (sender, mut body) = mpsc::channel(8);
        serve(
            Arc::clone(&feeds),
            name.clone(),
            receiver,
            sender,
            KEEP_ALIVE,
        );
        assert!(frame(&mut body).await.starts_with("data: ! opened "));
        let stream = feeds.find(&name).unwrap();

        // A session's feed: refused, never started, with an explicit problem.
        stream
            .follow("session", feed("/v1/sessions/0a-1b/feed"))
            .unwrap();
        let said = frame(&mut body).await;
        let prefix = "data: ! failed session 404 - ";
        assert!(said.starts_with(prefix), "{said}");
        let problem: Value = serde_json::from_str(said[prefix.len()..].trim_end()).unwrap();
        assert_eq!(problem["type"], "urn:meka-studio:feed-unavailable");
        assert_eq!(problem["title"], "Feed unavailable");
        assert_eq!(problem["status"], 404);
        assert!(
            problem["detail"]
                .as_str()
                .unwrap()
                .contains("session feeds"),
            "{problem}"
        );
        eventually(|| !stream.follows().contains_key("session")).await;

        // The server feed and folder watching are refused the same way.
        stream.follow("server", feed(SERVER_FEED)).unwrap();
        let said = frame(&mut body).await;
        assert!(said.starts_with("data: ! failed server 404 - "), "{said}");
        eventually(|| !stream.follows().contains_key("server")).await;
        stream
            .follow(
                "folders",
                Follow::Folders {
                    paths: vec!["/w".into()],
                },
            )
            .unwrap();
        let said = frame(&mut body).await;
        assert!(said.starts_with("data: ! failed folders 404 - "), "{said}");
        assert!(said.contains("watch folders"), "{said}");
        eventually(|| !stream.follows().contains_key("folders")).await;

        // The stream is still open for the follows that come next.
        assert!(feeds.find(&name).is_ok());
        stream.unfollow("never-followed");
    }

    #[tokio::test]
    async fn a_follow_let_go_cannot_send_after_its_key_moved_on() {
        let feeds = Arc::new(Feeds::default());
        let (name, _receiver) = feeds.open().unwrap();
        let stream = feeds.find(&name).unwrap();
        let old = Following {
            stream: Arc::clone(&stream),
            key: "k".into(),
            generation: 0,
        };
        // Nothing follows the key yet.
        assert!(
            !old.send(Out {
                text: "late\n".into()
            })
            .await
        );
        // While its generation holds the key it may send.
        let task = tokio::spawn(std::future::pending::<()>());
        stream
            .follows()
            .insert("k".into(), (0, task.abort_handle()));
        assert!(
            old.send(Out {
                text: "now\n".into()
            })
            .await
        );
        task.abort();
    }

    #[tokio::test]
    async fn unfollowing_lets_go_of_a_live_follow() {
        let feeds = Arc::new(Feeds::default());
        let (name, _receiver) = feeds.open().unwrap();
        let stream = feeds.find(&name).unwrap();
        let held = tokio::spawn(std::future::pending::<()>());
        stream
            .follows()
            .insert("held".into(), (0, held.abort_handle()));
        stream.unfollow("held");
        assert!(
            timeout(WAIT, held)
                .await
                .unwrap()
                .unwrap_err()
                .is_cancelled()
        );
        assert!(stream.follows().is_empty());
    }

    #[tokio::test]
    async fn following_a_key_again_replaces_what_it_followed() {
        let feeds = Arc::new(Feeds::default());
        let (name, _receiver) = feeds.open().unwrap();
        let stream = feeds.find(&name).unwrap();
        let first = tokio::spawn(std::future::pending::<()>());
        stream
            .follows()
            .insert("k".into(), (0, first.abort_handle()));
        stream.follow("k", feed(SERVER_FEED)).unwrap();
        assert!(
            timeout(WAIT, first)
                .await
                .unwrap()
                .unwrap_err()
                .is_cancelled()
        );
        // The new follow refuses and clears itself, leaving the key free.
        eventually(|| !stream.follows().contains_key("k")).await;
    }
}
