//! The owner's socket (a Unix socket, a named pipe on Windows): one JSON request per connection, one JSON reply.

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::error::{Error, Result};
use crate::registry::Registry;
use crate::session::Status;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// A prompt. While the agent starts it is held, unanswered, behind the starter's own.
    Send {
        prompt: String,
    },
    /// The prompt of the process that started the owner: queued and answered at once, also while the agent starts.
    First {
        prompt: String,
    },
    Cancel,
    Answer {
        request: String,
        option: String,
    },
    Set {
        option: String,
        value: String,
    },
    Status,
    Close,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The owner is stopping, or stopped before it looked at the request: it did nothing with it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopping: bool,
    /// send: the turn the prompt runs as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
}

impl Reply {
    pub fn ok() -> Self {
        Self { ok: true, error: None, stopping: false, turn: None, status: None }
    }

    pub(crate) fn stopping() -> Self {
        Self { ok: false, error: Some("the session is stopping; send again to resume it".into()), stopping: true, turn: None, status: None }
    }

    pub fn from_result<T>(result: Result<T>, fill: impl FnOnce(&mut Self, T)) -> Self {
        match result {
            Ok(value) => {
                let mut reply = Self::ok();
                fill(&mut reply, value);
                reply
            }
            Err(error) => Self { ok: false, error: Some(error.to_string()), stopping: false, turn: None, status: None },
        }
    }

    pub fn into_result(self) -> Result<Self> {
        if self.ok { Ok(self) } else { Err(Error::Invalid(self.error.unwrap_or_else(|| "the session's owner refused the request".into()))) }
    }
}

/// A connection to or from an owner.
pub trait Conn: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Conn for T {}
pub type Stream = Box<dyn Conn>;

/// The wait after a failed accept, so that a lasting error doesn't use a CPU core. Shorter than a stopping owner's wait
/// for its last clients.
const ACCEPT_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// The owner's end of the socket.
pub struct Listener {
    #[cfg(unix)]
    inner: tokio::net::UnixListener,
    /// The exclusive lock on the session's lock file, held as long as the owner listens.
    #[cfg(unix)]
    _lock: std::fs::File,
    #[cfg(windows)]
    pipe: String,
    #[cfg(windows)]
    next: tokio::net::windows::named_pipe::NamedPipeServer,
}

impl Listener {
    pub async fn accept(&mut self) -> std::io::Result<Stream> {
        #[cfg(unix)]
        {
            let (stream, _) = self.inner.accept().await?;
            Ok(Box::new(stream))
        }
        #[cfg(windows)]
        {
            self.next.connect().await?;
            // A new instance for the next client before this one is handed off.
            let fresh = tokio::net::windows::named_pipe::ServerOptions::new().create(&self.pipe)?;
            Ok(Box::new(std::mem::replace(&mut self.next, fresh)))
        }
    }

    /// The next client. After an error, such as no free file descriptor, it accepts again until one comes.
    pub(crate) async fn next_client(&mut self) -> Stream {
        loop {
            match self.accept().await {
                Ok(stream) => return stream,
                Err(_) => tokio::time::sleep(ACCEPT_PAUSE).await,
            }
        }
    }

    /// Stops listening: passes on the clients that connected before, until none comes for `wait`. A Windows pipe has no
    /// name to remove first, so it takes one more client and none after it: clients that keep asking would hold up the
    /// next owner, which can't create the pipe before this one is gone.
    pub(crate) async fn last_clients(self, wait: std::time::Duration, mut each: impl FnMut(Stream)) {
        #[cfg(unix)]
        {
            let mut listener = self;
            while let Ok(stream) = tokio::time::timeout(wait, listener.next_client()).await {
                each(stream);
            }
        }
        #[cfg(windows)]
        if let Ok(Ok(())) = tokio::time::timeout(wait, self.next.connect()).await {
            each(Box::new(self.next));
        }
    }
}

fn owned_elsewhere(session: &str) -> Error {
    Error::Invalid(format!("session {session} already has an owner; use `harnessmux send {session}`"))
}

/// How long a new owner waits for the one before it to end: that one lets go of the session a moment after its socket,
/// and on Windows still answers its last clients.
pub(crate) const HANDOVER_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Binds the session's socket. An owner that holds the session but says it is stopping, or no longer answers, is ending:
/// waits for that.
pub async fn listen(registry: &Registry, session: &str) -> Result<Listener> {
    let deadline = tokio::time::Instant::now() + HANDOVER_LIMIT;
    loop {
        if let Some(listener) = try_listen(registry, session).await? {
            return Ok(listener);
        }
        let owner = tokio::time::timeout_at(deadline, owner_state(registry, session)).await;
        if !matches!(owner, Ok(OwnerState::None | OwnerState::Stopping)) || tokio::time::Instant::now() >= deadline {
            return Err(owned_elsewhere(session));
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// How often an owner makes a socket directory again that other sessions remove before it binds there.
#[cfg(unix)]
const BIND_TRIES: u32 = 100;

/// Binds the session's socket; `None` while another process owns the session. A socket left by an owner that died is
/// replaced. On Unix the owner first takes the session's lock file, so two owners starting at once can't both find the
/// socket stale and replace each other's.
async fn try_listen(registry: &Registry, session: &str) -> Result<Option<Listener>> {
    let raw = registry.socket_name(session);
    #[cfg(unix)]
    {
        let crate::registry::SessionLock::Held(lock) = registry.lock_session(session, true)? else { return Ok(None) };
        let path = std::path::Path::new(&raw);
        let mut tries = 0;
        loop {
            tries += 1;
            if let Some(dir) = path.parent() {
                registry.socket_dir(dir, true)?;
            }
            // Holding the lock, a socket is stale unless an owner from a harnessmux without the lock still answers on it.
            if path.exists() {
                if connect(registry, session).await.is_ok() {
                    return Ok(None);
                }
                let _ = std::fs::remove_file(path);
            }
            return match tokio::net::UnixListener::bind(path) {
                Ok(inner) => Ok(Some(Listener { inner, _lock: lock })),
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => Ok(None),
                // The state directory's last other session just removed the empty directory: make it again. macOS says
                // `EINVAL` (`InvalidInput`) when it goes during the bind.
                Err(error) if tries < BIND_TRIES && matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput) => continue,
                Err(error) => Err(Error::io(format!("listening on {raw}"), error)),
            };
        }
    }
    #[cfg(windows)]
    {
        let pipe = format!(r"\\.\pipe\{raw}");
        match tokio::net::windows::named_pipe::ServerOptions::new().first_pipe_instance(true).create(&pipe) {
            Ok(next) => Ok(Some(Listener { pipe, next })),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(None),
            Err(error) => Err(Error::io(format!("listening on {pipe}"), error)),
        }
    }
}

async fn connect(registry: &Registry, session: &str) -> Result<Stream> {
    let raw = registry.socket_name(session);
    let fail = |error| Error::io(format!("connecting to the owner of {session}"), error);
    #[cfg(unix)]
    {
        if let Some(dir) = std::path::Path::new(&raw).parent() {
            registry.socket_dir(dir, false)?;
        }
        Ok(Box::new(tokio::net::UnixStream::connect(&raw).await.map_err(fail)?))
    }
    #[cfg(windows)]
    {
        const ERROR_PIPE_BUSY: i32 = 231;
        let pipe = format!(r"\\.\pipe\{raw}");
        for _ in 0..50 {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(&pipe) {
                Ok(client) => return Ok(Box::new(client)),
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
                Err(error) => return Err(fail(error)),
            }
        }
        Err(fail(std::io::Error::other("the pipe stayed busy")))
    }
}

/// How long an owner may take to answer; it answers from its event loop, so this is generous.
const ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Sends one request to the session's owner. Fails with [`Error::Io`] when no owner runs.
pub async fn request(registry: &Registry, session: &str, request: &Request) -> Result<Reply> {
    answer_in_time(session, async { exchange(connect(registry, session).await?, request).await }).await
}

/// [`request`] that tells an owner that surely did nothing with it, as it is gone or stopping, from any other failure:
/// `None` then, so the caller can start an owner and ask again without the request running twice.
pub(crate) async fn offer(registry: &Registry, session: &str, request: &Request) -> Result<Option<Reply>> {
    answer_in_time(session, async {
        match connect(registry, session).await {
            Ok(stream) => exchange(stream, request).await.map(|reply| Some(reply).filter(|reply| !reply.stopping)),
            Err(Error::Io(..)) => Ok(None),
            Err(error) => Err(error),
        }
    })
    .await
}

async fn answer_in_time<T>(session: &str, answer: impl Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(ANSWER_TIMEOUT, answer).await {
        Ok(answer) => answer,
        Err(_) => Err(Error::Agent(format!("the owner of {session} did not answer within {} s", ANSWER_TIMEOUT.as_secs()))),
    }
}

async fn exchange(stream: Stream, request: &Request) -> Result<Reply> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut line = serde_json::to_string(request).map_err(|error| Error::Invalid(error.to_string()))?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await.map_err(|error| Error::io("writing to the session's owner", error))?;
    let mut answer = String::new();
    BufReader::new(reader).read_line(&mut answer).await.map_err(|error| Error::io("reading from the session's owner", error))?;
    serde_json::from_str(&answer).map_err(|error| Error::Protocol(format!("the session's owner answered {answer:?}: {error}")))
}

/// What a session's owner is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerState {
    None,
    /// Its agent isn't ready yet, or it took the connection and didn't answer in time.
    Starting,
    Ready,
    /// It takes no more prompts and ends soon.
    Stopping,
}

pub(crate) async fn owner_state(registry: &Registry, session: &str) -> OwnerState {
    match request(registry, session, &Request::Status).await {
        Ok(reply) if reply.status.as_ref().is_some_and(|status| status.starting) => OwnerState::Starting,
        Ok(reply) if reply.stopping || reply.status.as_ref().is_some_and(|status| status.stopping) => OwnerState::Stopping,
        Ok(_) => OwnerState::Ready,
        Err(error) if means_no_owner(&error) => OwnerState::None,
        Err(_) => OwnerState::Starting,
    }
}

/// Whether a failed [`request`] means that no process owns the session. After the answer timeout, the only
/// [`Error::Agent`], one still does: it is slow.
pub(crate) fn means_no_owner(error: &Error) -> bool {
    !matches!(error, Error::Agent(_))
}

/// Whether a process owns the session, also one whose agent still starts or that is slow to answer.
pub async fn owner_running(registry: &Registry, session: &str) -> bool {
    owner_state(registry, session).await != OwnerState::None
}

/// Reads one request from an accepted connection and writes the reply `answer` gives; drops `answer` when the client
/// goes away first.
pub async fn serve_one<F, Fut>(stream: Stream, answer: F)
where
    F: FnOnce(Request) -> Fut,
    Fut: std::future::Future<Output = Reply>,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    if reader.read_line(&mut line).await.is_err() {
        return;
    }
    let reply = match serde_json::from_str::<Request>(&line) {
        // The answer first, so that a request whose client is already gone still arrives.
        Ok(request) => tokio::select! {
            biased;
            reply = answer(request) => reply,
            _ = reader.read_u8() => return,
        },
        Err(error) => Reply { ok: false, error: Some(format!("bad request {line:?}: {error}")), stopping: false, turn: None, status: None },
    };
    if let Ok(mut text) = serde_json::to_string(&reply) {
        text.push('\n');
        let _ = writer.write_all(text.as_bytes()).await;
        let _ = writer.flush().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_tagged_json() {
        let line = serde_json::to_string(&Request::Answer { request: "p1".into(), option: "allow".into() }).unwrap();
        assert_eq!(line, r#"{"op":"answer","request":"p1","option":"allow"}"#);
        assert_eq!(serde_json::from_str::<Request>(r#"{"op":"status"}"#).unwrap(), Request::Status);
    }

    /// On Windows the pipe is then closing when the owner waits for a client (`ERROR_NO_DATA`); mio takes that as
    /// connected.
    #[tokio::test]
    async fn a_client_that_left_before_it_was_accepted_does_not_block_the_next() {
        let home = tempfile::tempdir().unwrap();
        let registry = Registry::new(home.path().to_path_buf());
        let mut listener = listen(&registry, "s").await.unwrap();
        for _ in 0..3 {
            drop(connect(&registry, "s").await.unwrap());
            serve_one(listener.accept().await.unwrap(), |_| async { Reply::ok() }).await;
        }
        let owner = tokio::spawn(async move { serve_one(listener.accept().await.unwrap(), |_| async { Reply::ok() }).await });
        assert!(request(&registry, "s", &Request::Status).await.unwrap().ok);
        owner.await.unwrap();
    }

    /// `prune` asks this of every old session; on Windows a client that opens the pipe takes its only free instance.
    #[tokio::test]
    async fn asking_whether_a_session_is_owned_does_not_connect_to_its_owner() {
        let home = tempfile::tempdir().unwrap();
        let registry = Registry::new(home.path().to_path_buf());
        let record = crate::registry::SessionRecord::new("s", "claude", home.path(), crate::profile::Profile::default()).unwrap();
        assert!(!registry.owned(&record));
        let mut listener = listen(&registry, "s").await.unwrap();
        assert!(registry.owned(&record));
        let client = tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept()).await;
        assert!(client.is_err(), "the check connected");
        // No instance is free until the owner accepts this client.
        let _client = connect(&registry, "s").await.unwrap();
        assert!(registry.owned(&record));
        listener.accept().await.unwrap();
        assert!(registry.owned(&record));
    }

    /// Clients that keep asking, as a starting `run` does, held the pipe of a stopped owner open.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_stopped_owner_lets_go_of_the_pipe_while_clients_keep_asking() {
        let home = tempfile::tempdir().unwrap();
        let registry = Registry::new(home.path().to_path_buf());
        let first = listen(&registry, "s").await.unwrap();
        let asking = registry.clone();
        let clients = tokio::spawn(async move {
            loop {
                let _ = owner_state(&asking, "s").await;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        let stopping = first.last_clients(std::time::Duration::from_millis(50), |stream| {
            tokio::spawn(serve_one(stream, |_| async { Reply::stopping() }));
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), stopping).await.expect("the owner kept taking clients");
        listen(&registry, "s").await.unwrap();
        clients.abort();
    }

    /// The last session of a deep state directory removes the sockets' directory while another one starts.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_owner_starts_while_its_socket_directory_is_being_removed() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        // Each failed try takes a removal, so fewer of them than tries per start can't fail it, however slow the machine.
        const REMOVALS: u32 = BIND_TRIES / 10;
        let home = tempfile::tempdir().unwrap();
        let registry = Registry::new(home.path().join("d".repeat(100)));
        let sockets = std::path::PathBuf::from(registry.socket_name("s")).parent().unwrap().to_path_buf();
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let left = std::sync::Arc::new(AtomicU32::new(0));
        let remover = std::thread::spawn({
            let (sockets, done, left) = (sockets.clone(), done.clone(), left.clone());
            move || {
                while !done.load(Ordering::Relaxed) {
                    if left.load(Ordering::Relaxed) > 0 && std::fs::remove_dir(&sockets).is_ok() {
                        left.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
        });
        let mut failed = None;
        for _ in 0..500 {
            left.store(REMOVALS, Ordering::Relaxed);
            match listen(&registry, "s").await {
                Ok(_listener) => std::fs::remove_file(registry.socket_name("s")).unwrap(),
                Err(error) => failed = Some(error),
            }
        }
        done.store(true, Ordering::Relaxed);
        remover.join().unwrap();
        let _ = std::fs::remove_dir(&sockets);
        assert!(failed.is_none(), "{failed:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_owner_is_refused_while_the_first_holds_the_session() {
        let home = tempfile::tempdir().unwrap();
        let registry = Registry::new(home.path().to_path_buf());
        let first = listen(&registry, "s").await.unwrap();
        // The moment a racing owner has found the socket stale: the file is gone, the first owner still runs.
        std::fs::remove_file(registry.socket_name("s")).unwrap();
        let second = listen(&registry, "s").await;
        assert!(matches!(&second, Err(Error::Invalid(message)) if message.contains("already has an owner")), "{:?}", second.err());
        drop(first);
        listen(&registry, "s").await.unwrap();
    }
}
