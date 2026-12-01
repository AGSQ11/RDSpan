//! Clipboard redirection (CLIPRDR): text, HTML, images and files in both directions.
//!
//! # Architecture
//!
//! The engine side is a thin proxy. [`ProxyBackend`] implements
//! [`ironrdp_cliprdr::backend::CliprdrBackend`] and turns callbacks into
//! [`ClipboardEvent`]s for the UI; the UI answers with [`ClipboardCommand`]s that the
//! session loop applies to the `CLIPRDR` processor through [`handle_command`].
//! All format conversions (UTF-16/CRLF, DIB <-> PNG, CF_HTML) happen here
//! ([`convert`]); the UI only sees UTF-8 text, plain HTML fragments, PNG bytes and
//! `text/uri-list` payloads ([`ClipKind`]).
//!
//! ```text
//!  local copy   UI --LocalFormats / LocalFiles--> engine --FormatList--> server
//!  server asks  engine --DataRequest(kind)--> UI --FormatData{kind,data}--> engine --> server
//!  remote copy  server --FormatList--> engine --RemoteCopy(kinds)--> UI
//!  local paste  UI --Request(kind)--> engine --FormatDataRequest--> server
//!               server --data--> engine --Data{kind,data}--> UI
//! ```
//!
//! # Files
//!
//! *Local to remote*: the UI sends the copied paths ([`ClipboardCommand::LocalFiles`]); the
//! engine enumerates directories recursively (at most [`files::MAX_ENTRIES`] entries),
//! advertises `FileGroupDescriptorW` and serves `FileContents` SIZE/RANGE requests by
//! reading the files on demand. Lock/unlock snapshots keep serving the offered list while
//! the clipboard changes.
//!
//! *Remote to local*: on [`ClipboardCommand::Request`] of [`ClipKind::Files`] the engine
//! fetches the file list, downloads every file in 1 MiB ranges into
//! `$XDG_CACHE_HOME/rdspan/clipboard/<pid>-<n>/` and then answers
//! [`ClipboardEvent::Data`] with a `text/uri-list` of the top-level entries. Limits:
//! [`files::MAX_TOTAL_BYTES`] (2 GiB, enforced on real sizes: files without a size in the
//! list are asked for with a SIZE request) and [`files::MAX_ENTRIES`] per paste. Cache
//! directories are mode 0700; name collisions get a ` (2)` suffix; the previous paste
//! directory is deleted when the next download starts and stale `<pid>-<n>` directories
//! older than a day (never this process's) are removed when a session starts.
//!
//! # Ordering
//!
//! CLIPRDR responses carry no request id, so the engine keeps exactly one client paste
//! request and one server data request outstanding, queues the rest, answers the server
//! strictly in request order, times out unanswered requests (30 s) and discards late
//! responses after a new remote format list. Symlinks are never offered and every served
//! file must resolve below a copied root.

pub mod convert;
pub mod files;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ironrdp_cliprdr::backend::CliprdrBackend;
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_cliprdr::{Client, Cliprdr, CliprdrClient, CliprdrSvcMessages};
use ironrdp_connector::ClientConnector;
use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_session::ActiveStage;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, trace, warn};

use self::convert::{RemoteFormats, Wire};
use self::files::LocalList;
use super::EngineEvent;
use super::channels::{EngineContext, InternalCommand, SessionInput};

/// Download range size for remote files.
const CHUNK: u32 = 1024 * 1024;
/// Largest range served to the server from a local file.
const MAX_SERVE: u32 = 16 * 1024 * 1024;
/// Interval of the lock/transfer timeout maintenance tick.
const TICK: Duration = Duration::from_secs(5);
/// A paste or server data request unanswered for this long is failed.
const REQUEST_TIMEOUT_MS: u64 = 30_000;
/// A file download without progress for this long is failed.
const DOWNLOAD_STALL_MS: u64 = 60_000;
/// Queued server requests beyond this are ignored (flood protection).
const MAX_SERVER_QUEUE: usize = 64;
/// Constant client temporary directory name sent to the server (no local paths leak).
const TEMP_DIR_ON_WIRE: &str = "rdspan-clipboard";

/// Clipboard content classes exchanged with the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipKind {
    /// Plain text; data is UTF-8 with LF line ends.
    Text,
    /// HTML; data is the plain HTML fragment in UTF-8 (CF_HTML framing is added/removed here).
    Html,
    /// Image; data is PNG.
    Image,
    /// Files; only used in [`ClipboardEvent::RemoteCopy`], [`ClipboardCommand::Request`] and
    /// [`ClipboardEvent::Data`] (data is a CRLF separated `text/uri-list`).
    Files,
}

/// UI to engine clipboard commands.
#[derive(Debug, Clone)]
pub enum ClipboardCommand {
    /// The local clipboard now offers these kinds (`Files` is ignored, use
    /// [`Self::LocalFiles`]). An empty list means nothing exportable.
    LocalFormats(Vec<ClipKind>),
    /// The local clipboard now holds these files or folders (paths from `text/uri-list`).
    LocalFiles(Vec<PathBuf>),
    /// Answer to the oldest outstanding [`ClipboardEvent::DataRequest`].
    FormatData {
        /// Requested kind.
        kind: ClipKind,
        /// Data in the neutral form documented on [`ClipKind`].
        data: Vec<u8>,
    },
    /// The oldest outstanding data request could not be served.
    FormatDataFailed(ClipKind),
    /// A local application pastes remote data of this kind; answered by
    /// [`ClipboardEvent::Data`] or [`ClipboardEvent::DataFailed`]. Repeated requests for a
    /// kind that is already in flight are merged into the one answer.
    Request(ClipKind),
}

/// Engine to UI clipboard events.
#[derive(Debug, Clone)]
pub enum ClipboardEvent {
    /// The channel is ready; re-send the current local clipboard state.
    Ready,
    /// The remote clipboard changed and offers these kinds (empty: nothing usable).
    RemoteCopy(Vec<ClipKind>),
    /// The server wants our clipboard data; answer with [`ClipboardCommand::FormatData`].
    /// At most one request is outstanding at a time.
    DataRequest(ClipKind),
    /// Data for a [`ClipboardCommand::Request`].
    Data {
        /// Kind requested.
        kind: ClipKind,
        /// Neutral data, see [`ClipKind`].
        data: Vec<u8>,
    },
    /// A [`ClipboardCommand::Request`] failed.
    DataFailed(ClipKind),
    /// Non-fatal problem worth showing or logging.
    Error(String),
}

static TRANSFER_SEQ: AtomicU64 = AtomicU64::new(1);

/// The one client paste request in flight.
#[derive(Debug, Clone)]
struct ActivePaste {
    kind: ClipKind,
    wire: Wire,
    /// Formats to try if the server fails to serve `wire`.
    fallbacks: Vec<(u32, Wire)>,
    started_ms: u64,
    /// Whether the PDU was handed to the channel (a response is then owed).
    sent: bool,
}

/// A server data request waiting to be shown to the UI.
#[derive(Debug, Clone, Copy)]
enum ServerReq {
    Ask(Wire),
    Reject,
}

/// File being written by a download.
struct Cur {
    idx: usize,
    file: std::fs::File,
    /// `None` until a SIZE request answered.
    size: Option<u64>,
    done: u64,
}

/// State of one remote-to-local file download.
struct Download {
    root: PathBuf,
    files: Vec<FileDescriptor>,
    clip_data_id: Option<u32>,
    next: usize,
    cur: Option<Cur>,
    stream_id: Option<u32>,
    top: Vec<PathBuf>,
    used: HashSet<PathBuf>,
    /// Sum of declared and resolved file sizes.
    total: u64,
    last_progress_ms: u64,
}

/// Backend proxy between `ironrdp-cliprdr` and the UI.
pub struct ProxyBackend {
    ctx: EngineContext,
    events: Option<mpsc::UnboundedSender<ClipboardEvent>>,
    forwarder: Option<JoinHandle<()>>,
    ticker: Option<JoinHandle<()>>,
    clip_root: PathBuf,
    local_kinds: Vec<ClipKind>,
    local_files: Arc<LocalList>,
    locked: HashMap<u32, Arc<LocalList>>,
    remote: RemoteFormats,
    /// Bumped on every remote format list.
    generation: u64,
    active_paste: Option<ActivePaste>,
    paste_queue: VecDeque<ClipKind>,
    /// Responses still owed by the server for requests we gave up on.
    stale_responses: usize,
    server_queue: VecDeque<ServerReq>,
    server_active: Option<(Wire, u64)>,
    download: Option<Download>,
    last_dir: Option<PathBuf>,
    next_stream: u32,
}

impl fmt::Debug for ProxyBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyBackend")
            .field("local_kinds", &self.local_kinds)
            .field("remote", &self.remote)
            .finish_non_exhaustive()
    }
}

impl_as_any!(ProxyBackend);

impl Drop for ProxyBackend {
    fn drop(&mut self) {
        for h in [self.ticker.take(), self.forwarder.take()]
            .into_iter()
            .flatten()
        {
            h.abort();
        }
    }
}

/// Run `f` against the CLIPRDR processor and return the bytes to write. Failures are
/// logged, never fatal for the session.
fn apply<F>(stage: &mut ActiveStage, f: F) -> Vec<u8>
where
    F: FnOnce(&mut CliprdrClient) -> PduResult<CliprdrSvcMessages<Client>>,
{
    let Some(c) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    match f(c) {
        Ok(msgs) => stage
            .process_svc_processor_messages(msgs)
            .unwrap_or_else(|e| {
                warn!("clipboard: cannot encode messages: {}", e.report());
                Vec::new()
            }),
        Err(e) => {
            debug!("clipboard operation refused: {}", e.report());
            Vec::new()
        }
    }
}

/// Backend access from a processor.
fn backend(c: &mut CliprdrClient) -> Option<&mut ProxyBackend> {
    c.downcast_backend_mut::<ProxyBackend>()
}

/// Register the CLIPRDR channel on `connector` (only when clipboard redirection is on).
pub fn attach(connector: &mut ClientConnector, ctx: &EngineContext) {
    if !ctx.settings.redirect_clipboard {
        return;
    }
    connector.attach_static_channel(Cliprdr::new(Box::new(ProxyBackend::new(ctx.clone()))));
}

use crate::fsutil::mkdir_private;

impl ProxyBackend {
    /// Create the backend; must run inside a tokio runtime to forward events.
    pub fn new(ctx: EngineContext) -> Self {
        let clip_root = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("rdspan")
            .join("clipboard");
        if let Err(e) = mkdir_private(&clip_root) {
            warn!("clipboard: cannot create {}: {e}", clip_root.display());
        }
        cleanup_old_dirs(&clip_root);
        let (events, forwarder) = match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                let (tx, mut rx) = mpsc::unbounded_channel::<ClipboardEvent>();
                let out = ctx.events.clone();
                let jh = h.spawn(async move {
                    while let Some(ev) = rx.recv().await {
                        if out.send(EngineEvent::Clipboard(ev)).await.is_err() {
                            break;
                        }
                    }
                });
                (Some(tx), Some(jh))
            }
            Err(_) => (None, None),
        };
        Self {
            clip_root,
            ctx,
            events,
            forwarder,
            ticker: None,
            local_kinds: Vec::new(),
            local_files: Arc::new(LocalList::default()),
            locked: HashMap::new(),
            remote: RemoteFormats::default(),
            generation: 0,
            active_paste: None,
            paste_queue: VecDeque::new(),
            stale_responses: 0,
            server_queue: VecDeque::new(),
            server_active: None,
            download: None,
            last_dir: None,
            next_stream: 1,
        }
    }

    fn emit(&self, ev: ClipboardEvent) {
        if let Some(tx) = &self.events {
            let _ = tx.send(ev);
        }
    }

    /// Queue work for the session loop (runs on the session task with the stage).
    fn queue<F>(&self, f: F)
    where
        F: FnOnce(&mut CliprdrClient) -> PduResult<CliprdrSvcMessages<Client>> + Send + 'static,
    {
        let _ = self
            .ctx
            .session_tx
            .send(SessionInput::Internal(InternalCommand::WithStage(
                Box::new(move |stage| Ok(apply(stage, f))),
            )));
    }

    fn wire_formats(&self) -> Vec<ClipboardFormat> {
        convert::local_formats(&self.local_kinds)
            .into_iter()
            .map(|(id, name)| {
                let f = ClipboardFormat::new(ClipboardFormatId::new(id));
                match name {
                    Some(n) => f.with_name(ClipboardFormatName::new(n)),
                    None => f,
                }
            })
            .collect()
    }

    // ---- client paste requests (one in flight, FIFO queue) ----

    fn request_paste(&mut self, kind: ClipKind) {
        let in_flight = self.active_paste.as_ref().is_some_and(|a| a.kind == kind)
            || self.paste_queue.contains(&kind)
            || (kind == ClipKind::Files && self.download.is_some());
        if in_flight {
            return;
        }
        self.paste_queue.push_back(kind);
        self.pump_paste();
    }

    fn pump_paste(&mut self) {
        while self.active_paste.is_none() {
            let Some(kind) = self.paste_queue.pop_front() else {
                return;
            };
            let mut cands = self.remote.get(kind).iter().copied();
            let Some((id, wire)) = cands.next() else {
                self.emit(ClipboardEvent::DataFailed(kind));
                continue;
            };
            self.active_paste = Some(ActivePaste {
                kind,
                wire,
                fallbacks: cands.collect(),
                started_ms: self.now_ms(),
                sent: false,
            });
            self.send_paste(id);
        }
    }

    fn send_paste(&self, id: u32) {
        let generation = self.generation;
        self.queue(move |c| {
            let Some(b) = backend(c) else {
                return Ok(Vec::new().into());
            };
            if b.generation != generation {
                return Ok(Vec::new().into());
            }
            let Some(a) = b.active_paste.as_mut() else {
                return Ok(Vec::new().into());
            };
            a.sent = true;
            match c.initiate_paste(ClipboardFormatId::new(id)) {
                Ok(m) => Ok(m),
                Err(e) => {
                    debug!("paste request refused: {}", e.report());
                    if let Some(b) = backend(c) {
                        b.fail_active_paste(generation, false);
                    }
                    Ok(Vec::new().into())
                }
            }
        });
    }

    /// Give up on the active paste (`owed`: the server may still answer it later).
    fn fail_active_paste(&mut self, generation: u64, owed: bool) {
        if generation != self.generation {
            return;
        }
        if let Some(a) = self.active_paste.take() {
            if owed && a.sent {
                self.stale_responses += 1;
            }
            self.emit(ClipboardEvent::DataFailed(a.kind));
        }
        self.pump_paste();
    }

    // ---- server data requests (answered strictly in order) ----

    fn pump_server(&mut self) {
        while self.server_active.is_none() {
            match self.server_queue.pop_front() {
                None => return,
                Some(ServerReq::Reject) => {
                    self.queue(|c| c.submit_format_data(OwnedFormatDataResponse::new_error()));
                }
                Some(ServerReq::Ask(w)) => {
                    self.server_active = Some((w, self.now_ms()));
                    self.emit(ClipboardEvent::DataRequest(w.kind()));
                }
            }
        }
    }

    /// Response for the outstanding server request, if `kind` matches it.
    fn take_server_answer(
        &mut self,
        kind: ClipKind,
        data: Option<Vec<u8>>,
    ) -> Option<OwnedFormatDataResponse> {
        let (w, _) = self.server_active.filter(|(w, _)| w.kind() == kind)?;
        self.server_active = None;
        Some(match data.map(|d| convert::to_wire(w, &d)) {
            Some(Ok(bytes)) => OwnedFormatDataResponse::new_data(bytes),
            Some(Err(e)) => {
                warn!("clipboard: {e}");
                OwnedFormatDataResponse::new_error()
            }
            None => OwnedFormatDataResponse::new_error(),
        })
    }

    fn check_timeouts(&mut self) {
        let now = self.now_ms();
        self.check_timeouts_at(now);
    }

    fn check_timeouts_at(&mut self, now: u64) {
        if self
            .active_paste
            .as_ref()
            .is_some_and(|a| now.saturating_sub(a.started_ms) > REQUEST_TIMEOUT_MS)
        {
            self.emit(ClipboardEvent::Error(
                "the remote computer did not answer a clipboard request".into(),
            ));
            // A timeout is not an owed response: the server may never answer.
            self.fail_active_paste(self.generation, false);
        }
        if self
            .server_active
            .is_some_and(|(_, t)| now.saturating_sub(t) > REQUEST_TIMEOUT_MS)
        {
            self.server_active = None;
            self.queue(|c| c.submit_format_data(OwnedFormatDataResponse::new_error()));
            self.pump_server();
        }
        let stalled = self
            .download
            .as_ref()
            .is_some_and(|d| now.saturating_sub(d.last_progress_ms) > DOWNLOAD_STALL_MS);
        if stalled {
            self.fail_download("transfer stalled");
        }
    }

    // ---- file download ----

    fn fail_download(&mut self, msg: &str) {
        self.download = None;
        self.emit(ClipboardEvent::Error(format!("file paste failed: {msg}")));
        self.emit(ClipboardEvent::DataFailed(ClipKind::Files));
    }

    fn start_download(&mut self, list: &[FileDescriptor], clip_data_id: Option<u32>) {
        let total: u64 = list
            .iter()
            .filter_map(|f| f.file_size)
            .fold(0, u64::saturating_add);
        if list.len() > files::MAX_ENTRIES || total > files::MAX_TOTAL_BYTES {
            self.fail_download(&format!(
                "{} entries / {total} bytes exceed the limit ({} entries, {} bytes)",
                list.len(),
                files::MAX_ENTRIES,
                files::MAX_TOTAL_BYTES
            ));
            return;
        }
        if let Some(old) = self.last_dir.take() {
            let _ = std::fs::remove_dir_all(old);
        }
        let n = TRANSFER_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = self.clip_root.join(format!("{}-{n}", std::process::id()));
        if let Err(e) = mkdir_private(&root) {
            self.fail_download(&format!("cannot create {}: {e}", root.display()));
            return;
        }
        self.last_dir = Some(root.clone());
        self.download = Some(Download {
            root,
            files: list.to_vec(),
            clip_data_id,
            next: 0,
            cur: None,
            stream_id: None,
            top: Vec::new(),
            used: HashSet::new(),
            total,
            last_progress_ms: self.now_ms(),
        });
        self.drive_download();
    }

    /// Advance the download until a request is in flight or everything is done.
    fn drive_download(&mut self) {
        loop {
            let now = self.now_ms();
            let Some(dl) = self.download.as_mut() else {
                return;
            };
            dl.last_progress_ms = now;
            if let Some(cur) = &dl.cur {
                let (flags, position, requested_size) = match cur.size {
                    None => (FileContentsFlags::SIZE, 0, 8),
                    Some(size) => {
                        let remaining = size.saturating_sub(cur.done);
                        if remaining == 0 {
                            dl.cur = None;
                            continue;
                        }
                        (
                            FileContentsFlags::RANGE,
                            cur.done,
                            u32::try_from(remaining.min(u64::from(CHUNK))).unwrap_or(CHUNK),
                        )
                    }
                };
                let idx = cur.idx;
                let stream_id = self.next_stream;
                self.next_stream = self.next_stream.wrapping_add(1).max(1);
                dl.stream_id = Some(stream_id);
                let Ok(index) = i32::try_from(idx) else {
                    self.fail_download("file index out of range");
                    return;
                };
                let req = FileContentsRequest {
                    stream_id,
                    index,
                    flags,
                    position,
                    requested_size,
                    data_id: dl.clip_data_id,
                };
                self.queue(move |c| c.request_file_contents(req));
                return;
            }
            if dl.next >= dl.files.len() {
                let urls = files::make_uri_list(&dl.top);
                self.download = None;
                self.emit(ClipboardEvent::Data {
                    kind: ClipKind::Files,
                    data: urls.into_bytes(),
                });
                return;
            }
            let idx = dl.next;
            dl.next += 1;
            let d = &dl.files[idx];
            let Some(path) = files::dest_path(&dl.root, d.relative_path.as_deref(), &d.name) else {
                self.fail_download("unsafe file name from server");
                return;
            };
            let is_dir = d
                .attributes
                .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY));
            let is_root = d
                .relative_path
                .as_deref()
                .is_none_or(|r| r.trim_matches(['\\', '/']).is_empty());
            let size = d.file_size;
            let res = if is_dir {
                let r = path
                    .parent()
                    .map_or(Ok(()), mkdir_private)
                    .and_then(|()| mkdir_private(&path));
                dl.used.insert(path.clone());
                r.map(|()| (path.clone(), None))
            } else {
                path.parent()
                    .map_or(Ok(()), mkdir_private)
                    .and_then(|()| files::create_unique(&path, &mut dl.used))
                    .map(|(f, p)| (p, Some(f)))
            };
            match res {
                Ok((final_path, file)) => {
                    if is_root {
                        dl.top.push(final_path);
                    }
                    if let Some(file) = file {
                        dl.cur = Some(Cur {
                            idx,
                            file,
                            size,
                            done: 0,
                        });
                    }
                }
                Err(e) => {
                    let msg = format!("{}: {e}", path.display());
                    self.fail_download(&msg);
                    return;
                }
            }
        }
    }

    fn handle_file_response(&mut self, response: &FileContentsResponse<'_>) {
        let Some(dl) = self.download.as_mut() else {
            return;
        };
        if dl.stream_id != Some(response.stream_id()) {
            return;
        }
        dl.stream_id = None;
        if response.is_error() {
            self.fail_download("the remote computer could not read the file");
            return;
        }
        let Some(cur) = dl.cur.as_mut() else {
            return;
        };
        let outcome: Result<(), String> = match cur.size {
            None => match response.data_as_size() {
                Ok(sz) => {
                    dl.total = dl.total.saturating_add(sz);
                    if dl.total > files::MAX_TOTAL_BYTES {
                        Err(format!(
                            "transfer exceeds the {} byte limit",
                            files::MAX_TOTAL_BYTES
                        ))
                    } else {
                        cur.size = Some(sz);
                        Ok(())
                    }
                }
                Err(e) => Err(format!("bad size response: {e}")),
            },
            Some(size) => {
                let data = response.data();
                let room = usize::try_from(size.saturating_sub(cur.done)).unwrap_or(usize::MAX);
                let take = data.len().min(room);
                if take == 0 {
                    Err("empty range from the remote computer".into())
                } else {
                    cur.file
                        .write_all(&data[..take])
                        .map(|()| cur.done = cur.done.saturating_add(take as u64))
                        .map_err(|e| format!("write error: {e}"))
                }
            }
        };
        match outcome {
            Ok(()) => self.drive_download(),
            Err(m) => self.fail_download(&m),
        }
    }

    fn serve_file_contents(&self, request: &FileContentsRequest) {
        let list = request
            .data_id
            .and_then(|id| self.locked.get(&id).cloned())
            .unwrap_or_else(|| Arc::clone(&self.local_files));
        let stream_id = request.stream_id;
        let Some(f) = usize::try_from(request.index)
            .ok()
            .and_then(|i| list.files.get(i))
            .filter(|f| !f.is_dir)
            .cloned()
        else {
            self.queue(move |c| c.submit_file_contents(FileContentsResponse::new_error(stream_id)));
            return;
        };
        let is_size = request.flags.contains(FileContentsFlags::SIZE);
        let (pos, want) = (request.position, request.requested_size.min(MAX_SERVE));
        let session_tx = self.ctx.session_tx.clone();
        let job = move || {
            // SIZE and RANGE both come from the same locked snapshot `list`.
            let resp = match read_snapshot_file(&list, &f, is_size, pos, want) {
                Ok(FileReply::Size(size)) => {
                    FileContentsResponse::new_size_response(stream_id, size)
                }
                Ok(FileReply::Data(buf)) => FileContentsResponse::new_data_response(stream_id, buf),
                Err(e) => {
                    warn!("clipboard: cannot read local file: {e}");
                    FileContentsResponse::new_error(stream_id)
                }
            };
            let _ = session_tx.send(SessionInput::Internal(InternalCommand::WithStage(
                Box::new(move |stage| Ok(apply(stage, |c| c.submit_file_contents(resp)))),
            )));
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(job);
            }
            Err(_) => job(),
        }
    }
}

/// Answer to a FileContents request.
#[derive(Debug, PartialEq, Eq)]
enum FileReply {
    Size(u64),
    Data(Vec<u8>),
}

/// Serve SIZE or a RANGE of `f`, which must come from the snapshot `list` the permission
/// check runs against.
fn read_snapshot_file(
    list: &LocalList,
    f: &files::LocalFile,
    is_size: bool,
    pos: u64,
    want: u32,
) -> std::io::Result<FileReply> {
    if !list.allows(&f.path) {
        warn!(
            "clipboard: refusing to serve {} (outside copied tree)",
            f.path.display()
        );
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    if is_size {
        let size = std::fs::metadata(&f.path).map_or(f.size, |m| m.len());
        return Ok(FileReply::Size(size));
    }
    let mut file = std::fs::File::open(&f.path)?;
    file.seek(SeekFrom::Start(pos))?;
    let mut buf = Vec::new();
    file.take(u64::from(want)).read_to_end(&mut buf)?;
    Ok(FileReply::Data(buf))
}

/// Remove stale `<pid>-<n>` cache directories older than a day. Directories of the
/// current process id and anything not matching that pattern are left alone.
fn cleanup_old_dirs(root: &Path) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let mine = format!("{}-", std::process::id());
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = name.split_once('-').is_some_and(|(a, b)| {
            !a.is_empty() && !b.is_empty() && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit())
        });
        if !ours || name.starts_with(&mine) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(24 * 3600));
        if old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

impl CliprdrBackend for ProxyBackend {
    fn temporary_directory(&self) -> &str {
        TEMP_DIR_ON_WIRE
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        self.stale_responses = 0;
        self.emit(ClipboardEvent::Ready);
        if let (true, Ok(h)) = (self.ticker.is_none(), tokio::runtime::Handle::try_current()) {
            let tx = self.ctx.session_tx.clone();
            self.ticker = Some(h.spawn(async move {
                let mut iv = tokio::time::interval(TICK);
                loop {
                    iv.tick().await;
                    let job = InternalCommand::WithStage(Box::new(|stage| {
                        Ok(apply(stage, |c| {
                            if let Some(b) = backend(c) {
                                b.check_timeouts();
                            }
                            c.drive_timeouts()
                        }))
                    }));
                    if tx.send(SessionInput::Internal(job)).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn on_request_format_list(&mut self) {
        // Initial advertise: bundles capabilities, temporary directory and format list.
        let formats = self.wire_formats();
        self.queue(move |c| c.initiate_copy(&formats));
    }

    fn on_format_list_response(&mut self, ok: bool) {
        trace!(ok, "clipboard format list response");
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        capabilities: ClipboardGeneralCapabilityFlags,
    ) {
        debug!(?capabilities, "clipboard capabilities negotiated");
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let list: Vec<(u32, Option<String>)> = available_formats
            .iter()
            .map(|f| (f.id().value(), f.name().map(|n| n.value().to_string())))
            .collect();
        debug!(formats = ?list, "remote clipboard format list");
        // The new list invalidates everything in flight for the previous remote content.
        self.generation = self.generation.wrapping_add(1);
        self.stale_responses = 0;
        if let Some(a) = self.active_paste.take() {
            if a.sent {
                self.stale_responses += 1;
            }
            self.emit(ClipboardEvent::DataFailed(a.kind));
        }
        for k in std::mem::take(&mut self.paste_queue) {
            self.emit(ClipboardEvent::DataFailed(k));
        }
        if self.download.is_some() {
            self.fail_download("the remote clipboard changed");
        }
        // The remote now owns the clipboard: what we offered is gone.
        self.local_kinds.clear();
        self.local_files = Arc::new(LocalList::default());
        let remote = RemoteFormats::from_list(&list);
        let kinds = remote.kinds();
        self.remote = remote;
        self.emit(ClipboardEvent::RemoteCopy(kinds));
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let id = request.format.value();
        let wire = Wire::from_local_id(id).filter(|w| self.local_kinds.contains(&w.kind()));
        if self.server_queue.len() >= MAX_SERVER_QUEUE {
            warn!("clipboard: too many outstanding server requests; ignoring one");
            return;
        }
        self.server_queue.push_back(match wire {
            Some(w) => ServerReq::Ask(w),
            None => {
                debug!(id, "server requested a format we do not offer");
                ServerReq::Reject
            }
        });
        self.pump_server();
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if self.stale_responses > 0 {
            self.stale_responses -= 1;
            debug!("discarding a late clipboard response");
            return;
        }
        let Some(a) = self.active_paste.take() else {
            debug!("unexpected format data response");
            return;
        };
        let (kind, wire) = (a.kind, a.wire);
        let converted = if response.is_error() {
            debug!(
                ?wire,
                "remote answered the format data request with an error"
            );
            Err(String::from("the remote computer refused the format"))
        } else {
            debug!(?wire, len = response.data().len(), "format data received");
            convert::from_wire(wire, response.data()).map_err(|e| e.to_string())
        };
        match converted {
            Ok(data) => {
                self.emit(ClipboardEvent::Data { kind, data });
                self.pump_paste();
            }
            Err(e) => {
                let mut rest = a.fallbacks.into_iter();
                match rest.next() {
                    Some((id, next)) => {
                        debug!(?next, "retrying paste with the next format ({e})");
                        self.active_paste = Some(ActivePaste {
                            kind,
                            wire: next,
                            fallbacks: rest.collect(),
                            started_ms: self.now_ms(),
                            sent: false,
                        });
                        self.send_paste(id);
                    }
                    None => {
                        self.emit(ClipboardEvent::Error(format!(
                            "clipboard paste failed: {e}"
                        )));
                        self.emit(ClipboardEvent::DataFailed(kind));
                        self.pump_paste();
                    }
                }
            }
        }
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        if self.stale_responses > 0 {
            self.stale_responses -= 1;
            return;
        }
        if self
            .active_paste
            .as_ref()
            .is_some_and(|a| a.wire == Wire::FileList)
        {
            self.active_paste = None;
        }
        self.start_download(files, clip_data_id);
        self.pump_paste();
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        trace!(?request, "server requests file contents");
        self.serve_file_contents(&request);
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.handle_file_response(&response);
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        self.locked.insert(data_id.0, Arc::clone(&self.local_files));
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        self.locked.remove(&data_id.0);
    }
}

/// Apply a UI command to the clipboard channel. Returns the bytes to write to the server
/// (possibly empty). Never fails the session.
pub fn handle_command(stage: &mut ActiveStage, cmd: ClipboardCommand) -> Vec<u8> {
    match cmd {
        ClipboardCommand::LocalFormats(kinds) => apply(stage, |c| {
            let ready = c.is_ready();
            let Some(b) = backend(c) else {
                return Ok(Vec::new().into());
            };
            b.local_kinds = kinds
                .into_iter()
                .filter(|k| *k != ClipKind::Files)
                .collect();
            b.local_files = Arc::new(LocalList::default());
            let formats = b.wire_formats();
            if !ready {
                // Sent by `on_request_format_list` / after `Ready`.
                return Ok(Vec::new().into());
            }
            c.initiate_copy(&formats)
        }),
        ClipboardCommand::LocalFiles(paths) => {
            let list = files::expand_local_paths(&paths);
            if list.files.is_empty() {
                return Vec::new();
            }
            apply(stage, |c| {
                let ready = c.is_ready();
                let descs = files::descriptors(&list.files);
                if let Some(b) = backend(c) {
                    if list.truncated {
                        warn!(
                            "clipboard: copied file list truncated at {} entries / depth limit",
                            files::MAX_ENTRIES
                        );
                        b.emit(ClipboardEvent::Error(format!(
                            "The selection is too large: only the first {} items are offered to the remote computer",
                            files::MAX_ENTRIES
                        )));
                    }
                    b.local_kinds.clear();
                    b.local_files = Arc::new(list);
                }
                if !ready {
                    return Ok(Vec::new().into());
                }
                c.initiate_file_copy(descs)
            })
        }
        ClipboardCommand::FormatData { kind, data } => submit_data(stage, kind, Some(data)),
        ClipboardCommand::FormatDataFailed(kind) => submit_data(stage, kind, None),
        ClipboardCommand::Request(kind) => apply(stage, |c| {
            if let Some(b) = backend(c) {
                b.request_paste(kind);
            }
            Ok(Vec::new().into())
        }),
    }
}

fn submit_data(stage: &mut ActiveStage, kind: ClipKind, data: Option<Vec<u8>>) -> Vec<u8> {
    apply(stage, |c| {
        let Some(b) = backend(c) else {
            return Ok(Vec::new().into());
        };
        let Some(resp) = b.take_server_answer(kind, data) else {
            debug!(
                ?kind,
                "clipboard data without a matching outstanding server request; dropped"
            );
            return Ok(Vec::new().into());
        };
        b.pump_server();
        c.submit_format_data(resp)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ConnectionSettings;

    fn backend() -> ProxyBackend {
        let (events, _) = mpsc::channel(8);
        let (session_tx, _) = mpsc::unbounded_channel();
        ProxyBackend::new(EngineContext {
            settings: Arc::new(ConnectionSettings::default()),
            events,
            session_tx,
            egfx: false,
            rdpdr: Arc::default(),
            monitors: Arc::default(),
        })
    }

    fn sent_paste() -> ActivePaste {
        ActivePaste {
            kind: ClipKind::Text,
            wire: Wire::from_local_id(13).expect("unicode text"),
            fallbacks: Vec::new(),
            started_ms: 0,
            sent: true,
        }
    }

    #[test]
    fn size_comes_from_the_locked_snapshot() {
        // Unique per test: files.rs tests also create `rdspan-clip-test-<pid>` and wipe it,
        // and tests of one process run in parallel.
        let dir = std::env::temp_dir().join(format!("rdspan-clip-size-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.bin");
        let b = dir.join("b.bin");
        std::fs::write(&a, vec![1u8; 11]).unwrap();
        std::fs::write(&b, vec![2u8; 3]).unwrap();
        let mut be = backend();
        be.local_files = Arc::new(files::expand_local_paths(std::slice::from_ref(&a)));
        be.on_lock(LockDataId(7));
        // A new local copy while the transfer is locked.
        be.local_files = Arc::new(files::expand_local_paths(std::slice::from_ref(&b)));
        let list = Arc::clone(&be.locked[&7]);
        let f = list.files[0].clone();
        assert_eq!(
            read_snapshot_file(&list, &f, true, 0, 0).unwrap(),
            FileReply::Size(11)
        );
        assert_eq!(
            read_snapshot_file(&list, &f, false, 2, 4).unwrap(),
            FileReply::Data(vec![1; 4])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_contents_request_on_empty_snapshot_fails_without_panicking() {
        let (events, _) = mpsc::channel(8);
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let be = ProxyBackend::new(EngineContext {
            settings: Arc::new(ConnectionSettings::default()),
            events,
            session_tx,
            egfx: false,
            rdpdr: Arc::default(),
            monitors: Arc::default(),
        });
        for (index, data_id) in [(0, None), (5, None), (0, Some(99)), (i32::MAX, None)] {
            be.serve_file_contents(&FileContentsRequest {
                stream_id: 1,
                index,
                flags: FileContentsFlags::SIZE,
                position: 0,
                requested_size: 8,
                data_id,
            });
            // The failure response is queued immediately; no file job is spawned.
            assert!(session_rx.try_recv().is_ok(), "index {index} got no reply");
        }
    }

    #[test]
    fn timeouts_are_not_owed_responses() {
        let mut be = backend();
        be.active_paste = Some(sent_paste());
        be.check_timeouts_at(REQUEST_TIMEOUT_MS + 1);
        assert!(be.active_paste.is_none());
        assert_eq!(be.stale_responses, 0);
    }

    #[test]
    fn stale_counter_resets_on_new_list_and_ready() {
        let mut be = backend();
        be.stale_responses = 5;
        be.on_remote_copy(&[]);
        assert_eq!(be.stale_responses, 0);
        be.active_paste = Some(sent_paste());
        be.stale_responses = 5;
        be.on_remote_copy(&[]);
        // Only the request that was in flight when the list changed is still owed.
        assert_eq!(be.stale_responses, 1);
        be.on_ready();
        assert_eq!(be.stale_responses, 0);
    }
}
