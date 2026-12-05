//! Single owner of the local job index (docs/PLAN.md section 10, "Job index owner").
//!
//! Exactly one process at a time reads and writes `jobs.jsonl`: the one holding an exclusive
//! lock on `jobs.lock` next to it. A [`JobsHandle`] is lazy: on the first job operation it
//! takes the lock if it is free and then owns the `JobQueue` in-process; commands that never
//! touch jobs never take it. `buildwatch serve` and the TUI (the processes that run
//! `Core::start_background`) also accept job requests on a unix socket `jobs.sock` in the same
//! `0700` state directory (socket `0600`, peer uid checked). A process that finds the lock
//! taken sends every job request there instead.
//!
//! Wire format: one JSON [`Request`] line per connection, answered by one JSON response line.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::queue::{PRUNE_AFTER, PruneReport};
use super::{JobError, JobQueue, JobStore};
use crate::clock::Clock;
use crate::config::Config;
use crate::export::Exporter;
use crate::fsutil;
use crate::model::{Event, HostId, Job, JobClass, JobCmd, JobId, JobRequest, LogChunk};
use crate::transport::Transport;

/// Lock file next to the job index; holds the owner's pid as text.
pub const LOCK_FILE: &str = "jobs.lock";
/// Request socket next to the job index (unix only).
pub const SOCKET_FILE: &str = "jobs.sock";
/// Max bytes of one request line.
pub const REQUEST_MAX: usize = 1024 * 1024;
/// Max bytes of one response line.
pub const RESPONSE_MAX: usize = 64 * 1024 * 1024;
/// How long the owner waits for a client's request line.
const READ_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub fn lock_path(index: &Path) -> PathBuf {
    sibling(index, LOCK_FILE)
}

pub fn socket_path(index: &Path) -> PathBuf {
    sibling(index, SOCKET_FILE)
}

fn sibling(index: &Path, name: &str) -> PathBuf {
    match index.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(name),
        _ => PathBuf::from(name),
    }
}

fn owner_err(what: &str, e: impl std::fmt::Display) -> JobError {
    JobError::Owner(format!("{what}: {e}"))
}

/// The exclusive lock on the job index, held for the life of the owning process (released by
/// the OS when the process exits, so a crash never leaves a stale owner).
#[derive(Debug)]
pub struct OwnerLock {
    _file: File,
}

impl OwnerLock {
    /// Take the lock for `index` if no other process holds it. Creates the directory `0700` and
    /// the lock file `0600`, and writes this process's pid into it.
    pub fn try_acquire(index: &Path) -> Result<Option<Self>, JobError> {
        use std::io::Write;
        let path = lock_path(index);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fsutil::ensure_private_dir(parent).map_err(|e| owner_err("create dir", e))?;
        }
        fsutil::append_private(&path, b"").map_err(|e| owner_err("lock file", e))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| owner_err("lock file", e))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(owner_err("lock", e)),
        }
        file.set_len(0).map_err(|e| owner_err("lock file", e))?;
        (&file)
            .write_all(format!("{}\n", std::process::id()).as_bytes())
            .map_err(|e| owner_err("lock file", e))?;
        Ok(Some(Self { _file: file }))
    }
}

/// Pid recorded by the current (or last) owner, for messages.
pub fn owner_pid(index: &Path) -> Option<u32> {
    std::fs::read_to_string(lock_path(index))
        .ok()?
        .trim()
        .parse()
        .ok()
}

// ----- wire format ---------------------------------------------------------------------------

/// A job request sent to the owning process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    List,
    Get {
        id: JobId,
    },
    Submit {
        req: JobRequest,
    },
    SubmitCmd {
        host: HostId,
        class: JobClass,
        label: String,
        cmd: JobCmd,
    },
    Cancel {
        id: JobId,
    },
    Log {
        id: JobId,
        offset: u64,
    },
    Prune,
}

impl Request {
    /// Client-side deadline for the whole exchange.
    fn timeout(&self) -> Duration {
        match self {
            Request::Prune => Duration::from_secs(15 * 60),
            _ => Duration::from_secs(120),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Response {
    Ok(serde_json::Value),
    Err(WireError),
}

#[derive(Debug, Serialize, Deserialize)]
struct WireError {
    kind: ErrKind,
    message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ErrKind {
    UnknownJob,
    Failed,
}

impl From<&JobError> for WireError {
    fn from(e: &JobError) -> Self {
        match e {
            JobError::UnknownJob(id) => WireError {
                kind: ErrKind::UnknownJob,
                message: id.clone(),
            },
            other => WireError {
                kind: ErrKind::Failed,
                message: other.to_string(),
            },
        }
    }
}

impl From<WireError> for JobError {
    fn from(w: WireError) -> Self {
        match w.kind {
            ErrKind::UnknownJob => JobError::UnknownJob(w.message),
            ErrKind::Failed => JobError::Relayed(w.message),
        }
    }
}

/// Run one request against the owner's queue.
pub async fn handle(queue: &JobQueue, req: Request) -> Result<serde_json::Value, JobError> {
    fn v(x: impl Serialize) -> Result<serde_json::Value, JobError> {
        serde_json::to_value(x).map_err(|e| owner_err("encode", e))
    }
    match req {
        Request::List => v(queue.list()),
        Request::Get { id } => v(queue
            .get(&id)
            .ok_or_else(|| JobError::UnknownJob(id.to_string()))?),
        Request::Submit { req } => v(queue.submit(req).await?),
        Request::SubmitCmd {
            host,
            class,
            label,
            cmd,
        } => v(queue
            .submit_cmd(&host, class, label, super::remote_cmd(&cmd))
            .await?),
        Request::Cancel { id } => v(queue.cancel(&id).await?),
        Request::Log { id, offset } => v(queue.log(&id, offset).await?),
        Request::Prune => v(queue.prune(PRUNE_AFTER).await?),
    }
}

// ----- client --------------------------------------------------------------------------------

/// Sends job requests to the owning process.
#[derive(Debug, Clone)]
pub struct OwnerClient {
    index: PathBuf,
}

impl OwnerClient {
    pub fn new(index: &Path) -> Self {
        Self {
            index: index.to_path_buf(),
        }
    }

    pub fn socket(&self) -> PathBuf {
        socket_path(&self.index)
    }

    /// Send `req` and decode the owner's answer.
    pub async fn call<T: DeserializeOwned>(&self, req: &Request) -> Result<T, JobError> {
        let raw = tokio::time::timeout(req.timeout(), self.exchange(req))
            .await
            .map_err(|_| {
                JobError::Owner("no answer from the owning buildwatch process".into())
            })??;
        let resp: Response =
            serde_json::from_slice(&raw).map_err(|e| owner_err("bad response", e))?;
        match resp {
            Response::Ok(v) => serde_json::from_value(v).map_err(|e| owner_err("bad response", e)),
            Response::Err(w) => Err(w.into()),
        }
    }

    fn busy(&self, e: impl std::fmt::Display) -> JobError {
        let pid = owner_pid(&self.index).map_or_else(String::new, |p| format!(" (pid {p})"));
        JobError::Owner(format!(
            "another buildwatch process{pid} owns the job index and does not accept requests \
             ({e}); retry when it exits, or run job commands through `buildwatch serve` or the TUI"
        ))
    }

    #[cfg(unix)]
    async fn exchange(&self, req: &Request) -> Result<Vec<u8>, JobError> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let mut stream = tokio::net::UnixStream::connect(self.socket())
            .await
            .map_err(|e| self.busy(e))?;
        let mut line = serde_json::to_vec(req).map_err(|e| owner_err("encode", e))?;
        line.push(b'\n');
        stream
            .write_all(&line)
            .await
            .map_err(|e| owner_err("send", e))?;
        let mut out = Vec::new();
        BufReader::new(stream.take(RESPONSE_MAX as u64 + 1))
            .read_until(b'\n', &mut out)
            .await
            .map_err(|e| owner_err("receive", e))?;
        if out.len() > RESPONSE_MAX {
            return Err(JobError::Owner("response too large".into()));
        }
        if out.is_empty() {
            return Err(JobError::Owner("owner closed the connection".into()));
        }
        Ok(out)
    }

    #[cfg(not(unix))]
    async fn exchange(&self, _req: &Request) -> Result<Vec<u8>, JobError> {
        Err(self.busy("no request socket on this platform"))
    }
}

// ----- server --------------------------------------------------------------------------------

/// The owner's request socket, bound and ready to `serve`.
#[cfg(unix)]
#[derive(Debug)]
pub struct OwnerServer {
    listener: tokio::net::UnixListener,
    path: PathBuf,
    uid: u32,
}

#[cfg(unix)]
impl OwnerServer {
    /// Bind `jobs.sock` (replacing a stale file: the caller holds the `OwnerLock`), mode `0600`.
    /// Must be called inside a tokio runtime.
    pub fn bind(index: &Path, _lock: &OwnerLock) -> Result<Self, JobError> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let path = socket_path(index);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(owner_err("remove stale socket", e)),
        }
        let listener =
            tokio::net::UnixListener::bind(&path).map_err(|e| owner_err("bind socket", e))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| owner_err("chmod socket", e))?;
        let uid = std::fs::metadata(&path)
            .map_err(|e| owner_err("stat socket", e))?
            .uid();
        Ok(Self {
            listener,
            path,
            uid,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Accept requests until `shutdown` turns true; removes the socket file on the way out.
    pub async fn serve(
        self,
        queue: Arc<JobQueue>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        loop {
            tokio::select! {
                r = self.listener.accept() => match r {
                    Ok((stream, _)) => {
                        let ok = stream.peer_cred().is_ok_and(|c| c.uid() == self.uid);
                        if !ok {
                            tracing::warn!("job socket: refused a client with another uid");
                            continue;
                        }
                        let q = queue.clone();
                        tokio::spawn(async move { serve_conn(stream, q).await });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "job socket accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
                _ = stopped(&mut shutdown) => break,
            }
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Resolves once shutdown is requested or the sender is gone.
#[cfg(unix)]
async fn stopped(rx: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

#[cfg(unix)]
async fn serve_conn(stream: tokio::net::UnixStream, queue: Arc<JobQueue>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let (rd, mut wr) = stream.into_split();
    let mut line = Vec::new();
    let mut reader = BufReader::new(rd.take(REQUEST_MAX as u64 + 1));
    let read = reader.read_until(b'\n', &mut line);
    let resp = match tokio::time::timeout(READ_REQUEST_TIMEOUT, read).await {
        Ok(Ok(_)) if line.len() <= REQUEST_MAX => match serde_json::from_slice::<Request>(&line) {
            Ok(req) => match handle(&queue, req).await {
                Ok(v) => Response::Ok(v),
                Err(e) => Response::Err((&e).into()),
            },
            Err(e) => Response::Err((&owner_err("bad request", e)).into()),
        },
        Ok(Ok(_)) => Response::Err((&JobError::Owner("request too large".into())).into()),
        Ok(Err(e)) => Response::Err((&owner_err("read", e)).into()),
        Err(_) => return,
    };
    if let Ok(mut out) = serde_json::to_vec(&resp) {
        out.push(b'\n');
        let _ = wr.write_all(&out).await;
        let _ = wr.shutdown().await;
    }
}

// ----- handle ----------------------------------------------------------------------------------

/// Owner (queue in this process) or client (requests go to the owner's socket).
#[derive(Debug)]
enum Mode {
    Owner {
        queue: Arc<JobQueue>,
        lock: OwnerLock,
    },
    Client(OwnerClient),
}

/// What it takes to build the queue, kept until the handle is first used.
struct Deps {
    cfg: Arc<Config>,
    transport: Arc<dyn Transport>,
    clock: Arc<dyn Clock>,
    events: tokio::sync::broadcast::Sender<Event>,
    exporters: Vec<Box<dyn Exporter>>,
}

/// How this process reaches the job index: owning it, or through the owner's socket.
///
/// Lazy: nothing is locked or opened until the first job operation (or `is_owner`, `queue`,
/// `lock`), so commands that never touch jobs never take `jobs.lock` and never block `serve`
/// or the TUI from starting. [`JobsHandle::list_passive`] reads jobs without deciding.
pub struct JobsHandle {
    index: PathBuf,
    deps: std::sync::Mutex<Option<Deps>>,
    mode: std::sync::OnceLock<Mode>,
}

impl std::fmt::Debug for JobsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobsHandle")
            .field("index", &self.index)
            .field("mode", &self.mode.get())
            .finish()
    }
}

impl JobsHandle {
    /// A handle for the index at `index`. Does no I/O: the lock is tried (owning the index and
    /// loading the store if it is free, else becoming a client) on first use.
    pub fn open(
        index: &Path,
        cfg: Arc<Config>,
        transport: Arc<dyn Transport>,
        clock: Arc<dyn Clock>,
        events: tokio::sync::broadcast::Sender<Event>,
        exporters: Vec<Box<dyn Exporter>>,
    ) -> Result<Self, JobError> {
        Ok(Self {
            index: index.to_path_buf(),
            deps: std::sync::Mutex::new(Some(Deps {
                cfg,
                transport,
                clock,
                events,
                exporters,
            })),
            mode: std::sync::OnceLock::new(),
        })
    }

    /// True once the owner-or-client decision has been made.
    pub fn is_resolved(&self) -> bool {
        self.mode.get().is_some()
    }

    fn mode(&self) -> Result<&Mode, JobError> {
        if let Some(m) = self.mode.get() {
            return Ok(m);
        }
        let mut deps = self.deps.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = self.mode.get() {
            return Ok(m);
        }
        let Some(d) = deps.take() else {
            return Err(JobError::Owner("job index handle failed to open".into()));
        };
        let m = match OwnerLock::try_acquire(&self.index) {
            Ok(Some(lock)) => {
                let Deps {
                    cfg,
                    transport,
                    clock,
                    events,
                    exporters,
                } = d;
                let opened = JobStore::open(&self.index).and_then(|store| {
                    JobQueue::new(
                        cfg.clone(),
                        transport.clone(),
                        store,
                        clock.clone(),
                        events.clone(),
                        exporters,
                    )
                });
                match opened {
                    Ok(queue) => Mode::Owner {
                        queue: Arc::new(queue),
                        lock,
                    },
                    Err(e) => {
                        // Keep what can be kept so a later call may retry (exporters are gone).
                        *deps = Some(Deps {
                            cfg,
                            transport,
                            clock,
                            events,
                            exporters: Vec::new(),
                        });
                        return Err(e);
                    }
                }
            }
            Ok(None) => Mode::Client(OwnerClient::new(&self.index)),
            Err(e) => {
                *deps = Some(d);
                return Err(e);
            }
        };
        Ok(self.mode.get_or_init(|| m))
    }

    /// Resolve now; true when this process owns the index.
    pub fn is_owner(&self) -> bool {
        matches!(self.mode(), Ok(Mode::Owner { .. }))
    }

    /// The lock, if this process owns the index (resolving first).
    pub fn lock(&self) -> Option<&OwnerLock> {
        match self.mode() {
            Ok(Mode::Owner { lock, .. }) => Some(lock),
            _ => None,
        }
    }

    /// The in-process queue, if this process owns the index (resolving first).
    pub fn queue(&self) -> Option<&Arc<JobQueue>> {
        match self.mode() {
            Ok(Mode::Owner { queue, .. }) => Some(queue),
            _ => None,
        }
    }

    /// Jobs for read-only views (`status`) without taking the lock: the in-process queue when
    /// this process owns it; otherwise the running owner's answer over the socket, else the index file as
    /// last written (append-only lines, safe to read while another process appends).
    pub async fn list_passive(&self) -> Result<Vec<Job>, JobError> {
        if let Some(Mode::Owner { queue, .. }) = self.mode.get() {
            return Ok(queue.list());
        }
        #[cfg(unix)]
        if socket_path(&self.index).exists()
            && let Ok(jobs) = OwnerClient::new(&self.index).call(&Request::List).await
        {
            return Ok(jobs);
        }
        JobStore::at(&self.index).load()
    }

    pub async fn list(&self) -> Result<Vec<Job>, JobError> {
        match self.mode()? {
            Mode::Owner { queue, .. } => Ok(queue.list()),
            Mode::Client(c) => c.call(&Request::List).await,
        }
    }

    pub async fn get(&self, id: &JobId) -> Result<Job, JobError> {
        match self.mode()? {
            Mode::Owner { queue, .. } => queue
                .get(id)
                .ok_or_else(|| JobError::UnknownJob(id.to_string())),
            Mode::Client(c) => c.call(&Request::Get { id: id.clone() }).await,
        }
    }

    pub async fn submit(&self, req: JobRequest) -> Result<Job, JobError> {
        match self.mode()? {
            Mode::Owner { queue, .. } => queue.submit(req).await,
            Mode::Client(c) => c.call(&Request::Submit { req }).await,
        }
    }

    pub async fn submit_cmd(
        &self,
        host: &HostId,
        class: JobClass,
        label: String,
        cmd: crate::transport::RemoteCmd,
    ) -> Result<Job, JobError> {
        match self.mode()? {
            Mode::Owner { queue, .. } => queue.submit_cmd(host, class, label, cmd).await,
            Mode::Client(c) => {
                c.call(&Request::SubmitCmd {
                    host: host.clone(),
                    class,
                    label,
                    cmd: super::job_cmd(&cmd),
                })
                .await
            }
        }
    }

    pub async fn cancel(&self, id: &JobId) -> Result<Job, JobError> {
        match self.mode()? {
            Mode::Owner { queue, .. } => queue.cancel(id).await,
            Mode::Client(c) => c.call(&Request::Cancel { id: id.clone() }).await,
        }
    }

    pub async fn log(&self, id: &JobId, offset: u64) -> Result<LogChunk, JobError> {
        match self.mode()? {
            Mode::Owner { queue, .. } => queue.log(id, offset).await,
            Mode::Client(c) => {
                c.call(&Request::Log {
                    id: id.clone(),
                    offset,
                })
                .await
            }
        }
    }

    pub async fn prune(&self) -> Result<PruneReport, JobError> {
        match self.mode()? {
            Mode::Owner { queue, .. } => queue.prune(PRUNE_AFTER).await,
            Mode::Client(c) => c.call(&Request::Prune).await,
        }
    }
}
