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
//! [`files::MAX_TOTAL_BYTES`] (2 GiB) and [`files::MAX_ENTRIES`] per paste; the previous
//! paste directory is deleted when the next download starts and directories older than a
//! day are removed when a session starts.

pub mod convert;
pub mod files;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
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

use self::convert::{LoopGuard, RemoteFormats, Side, Wire};
use self::files::LocalFile;
use super::EngineEvent;
use super::channels::{EngineContext, InternalCommand, SessionInput};

/// Download range size for remote files.
const CHUNK: u32 = 1024 * 1024;
/// Largest range served to the server from a local file.
const MAX_SERVE: u32 = 16 * 1024 * 1024;
/// Interval of the lock/transfer timeout maintenance tick.
const TICK: Duration = Duration::from_secs(5);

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
    /// Answer to [`ClipboardEvent::DataRequest`].
    FormatData {
        /// Requested kind.
        kind: ClipKind,
        /// Data in the neutral form documented on [`ClipKind`].
        data: Vec<u8>,
    },
    /// The requested data could not be produced.
    FormatDataFailed(ClipKind),
    /// A local application pastes remote data of this kind; answered by
    /// [`ClipboardEvent::Data`] or [`ClipboardEvent::DataFailed`].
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
    /// Non-fatal problem worth logging.
    Error(String),
}

static TRANSFER_SEQ: AtomicU64 = AtomicU64::new(1);

/// State of one remote-to-local file download.
struct Download {
    root: PathBuf,
    files: Vec<FileDescriptor>,
    clip_data_id: Option<u32>,
    /// Next entry to start.
    next: usize,
    /// File being written: (entry index, file, size, bytes written).
    cur: Option<(usize, std::fs::File, u64, u64)>,
    stream_id: Option<u32>,
    top: Vec<PathBuf>,
}

/// Backend proxy between `ironrdp-cliprdr` and the UI.
pub struct ProxyBackend {
    ctx: EngineContext,
    events: Option<mpsc::UnboundedSender<ClipboardEvent>>,
    forwarder: Option<JoinHandle<()>>,
    ticker: Option<JoinHandle<()>>,
    temp_dir: String,
    clip_root: PathBuf,
    local_kinds: Vec<ClipKind>,
    local_files: Arc<Vec<LocalFile>>,
    locked: HashMap<u32, Arc<Vec<LocalFile>>>,
    remote: RemoteFormats,
    pending_paste: VecDeque<Wire>,
    pending_server: Vec<Wire>,
    guard: LoopGuard,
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

impl ProxyBackend {
    /// Create the backend; must run inside a tokio runtime to forward events.
    pub fn new(ctx: EngineContext) -> Self {
        let clip_root = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("rdspan")
            .join("clipboard");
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
            temp_dir: clip_root.to_string_lossy().into_owned(),
            clip_root,
            ctx,
            events,
            forwarder,
            ticker: None,
            local_kinds: Vec::new(),
            local_files: Arc::new(Vec::new()),
            locked: HashMap::new(),
            remote: RemoteFormats::default(),
            pending_paste: VecDeque::new(),
            pending_server: Vec::new(),
            guard: LoopGuard::default(),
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
        if let Err(e) = std::fs::create_dir_all(&root) {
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
        });
        self.drive_download();
    }

    /// Advance the download until a range request is in flight or everything is done.
    fn drive_download(&mut self) {
        loop {
            let Some(dl) = self.download.as_mut() else {
                return;
            };
            if let Some((idx, _, size, done)) = &dl.cur {
                let (idx, remaining) = (*idx, size.saturating_sub(*done));
                let position = *done;
                if remaining == 0 {
                    dl.cur = None;
                    continue;
                }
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
                    flags: FileContentsFlags::RANGE,
                    position,
                    requested_size: u32::try_from(remaining.min(u64::from(CHUNK))).unwrap_or(CHUNK),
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
            let size = d.file_size.unwrap_or(0);
            if d.relative_path.as_deref().is_none_or(str::is_empty) {
                dl.top.push(path.clone());
            }
            let res = if is_dir {
                std::fs::create_dir_all(&path).map(|()| None)
            } else {
                path.parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::File::create(&path))
                    .map(Some)
            };
            match res {
                Ok(Some(file)) if size > 0 => dl.cur = Some((idx, file, size, 0)),
                Ok(_) => {}
                Err(e) => {
                    let msg = format!("{}: {e}", path.display());
                    self.fail_download(&msg);
                    return;
                }
            }
        }
    }

    fn serve_file_contents(&self, request: &FileContentsRequest) {
        let files = request
            .data_id
            .and_then(|id| self.locked.get(&id).cloned())
            .unwrap_or_else(|| Arc::clone(&self.local_files));
        let stream_id = request.stream_id;
        let Some(f) = usize::try_from(request.index)
            .ok()
            .and_then(|i| files.get(i))
            .filter(|f| !f.is_dir)
            .cloned()
        else {
            self.queue(move |c| c.submit_file_contents(FileContentsResponse::new_error(stream_id)));
            return;
        };
        if request.flags.contains(FileContentsFlags::SIZE) {
            let size = std::fs::metadata(&f.path).map_or(f.size, |m| m.len());
            self.queue(move |c| {
                c.submit_file_contents(FileContentsResponse::new_size_response(stream_id, size))
            });
            return;
        }
        let (pos, want) = (request.position, request.requested_size.min(MAX_SERVE));
        let session_tx = self.ctx.session_tx.clone();
        let read = move || -> std::io::Result<Vec<u8>> {
            let mut file = std::fs::File::open(&f.path)?;
            file.seek(SeekFrom::Start(pos))?;
            let mut buf = Vec::new();
            file.take(u64::from(want)).read_to_end(&mut buf)?;
            Ok(buf)
        };
        let job = move || {
            let resp = match read() {
                Ok(buf) => FileContentsResponse::new_data_response(stream_id, buf),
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

/// Remove clipboard cache directories not modified for a day (crashed sessions).
fn cleanup_old_dirs(root: &std::path::Path) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for e in rd.flatten() {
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
        &self.temp_dir
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        self.emit(ClipboardEvent::Ready);
        if let (true, Ok(h)) = (self.ticker.is_none(), tokio::runtime::Handle::try_current()) {
            let tx = self.ctx.session_tx.clone();
            self.ticker = Some(h.spawn(async move {
                let mut iv = tokio::time::interval(TICK);
                loop {
                    iv.tick().await;
                    let job = InternalCommand::WithStage(Box::new(|stage| {
                        Ok(apply(stage, |c| c.drive_timeouts()))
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
        let remote = RemoteFormats::from_list(&list);
        let kinds = remote.kinds();
        let now = self.now_ms();
        self.remote = remote;
        if !kinds.is_empty() && !self.guard.admit(Side::Remote, &kinds, now) {
            debug!(?kinds, "remote copy is an echo of our own copy; ignored");
            self.remote = RemoteFormats::default();
            return;
        }
        self.emit(ClipboardEvent::RemoteCopy(kinds));
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let id = request.format.value();
        let wire = Wire::from_local_id(id).filter(|w| self.local_kinds.contains(&w.kind()));
        match wire {
            Some(w) => {
                self.pending_server.push(w);
                self.emit(ClipboardEvent::DataRequest(w.kind()));
            }
            None => {
                debug!(id, "server requested a format we do not offer");
                self.queue(|c| c.submit_format_data(OwnedFormatDataResponse::new_error()));
            }
        }
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let Some(wire) = self.pending_paste.pop_front() else {
            debug!("unexpected format data response");
            return;
        };
        let kind = wire.kind();
        if response.is_error() {
            self.emit(ClipboardEvent::DataFailed(kind));
            return;
        }
        match convert::from_wire(wire, response.data()) {
            Ok(data) => self.emit(ClipboardEvent::Data { kind, data }),
            Err(e) => {
                self.emit(ClipboardEvent::Error(format!(
                    "clipboard conversion failed: {e}"
                )));
                self.emit(ClipboardEvent::DataFailed(kind));
            }
        }
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        // The matching `Wire::FileList` marker was queued by the paste request.
        if self.pending_paste.front() == Some(&Wire::FileList) {
            self.pending_paste.pop_front();
        }
        self.start_download(files, clip_data_id);
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.serve_file_contents(&request);
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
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
        let Some((_, file, size, done)) = dl.cur.as_mut() else {
            return;
        };
        let data = response.data();
        let room = usize::try_from(size.saturating_sub(*done)).unwrap_or(usize::MAX);
        let take = data.len().min(room);
        if take == 0 {
            self.fail_download("empty range from the remote computer");
            return;
        }
        if let Err(e) = file.write_all(&data[..take]) {
            self.fail_download(&format!("write error: {e}"));
            return;
        }
        *done = done.saturating_add(take as u64);
        self.drive_download();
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
            let kinds: Vec<ClipKind> = kinds
                .into_iter()
                .filter(|k| *k != ClipKind::Files)
                .collect();
            let now = b.now_ms();
            if !kinds.is_empty() && !b.guard.admit(Side::Local, &kinds, now) {
                debug!(?kinds, "local copy is an echo of the remote copy; ignored");
                return Ok(Vec::new().into());
            }
            b.local_kinds = kinds;
            b.local_files = Arc::new(Vec::new());
            let formats = b.wire_formats();
            if !ready {
                // Sent by `on_request_format_list` / after `Ready`.
                return Ok(Vec::new().into());
            }
            c.initiate_copy(&formats)
        }),
        ClipboardCommand::LocalFiles(paths) => {
            let list = files::expand_local_paths(&paths);
            if list.is_empty() {
                return Vec::new();
            }
            apply(stage, |c| {
                if !c.is_ready() {
                    return Ok(Vec::new().into());
                }
                let descs = files::descriptors(&list);
                if let Some(b) = backend(c) {
                    b.local_kinds.clear();
                    b.local_files = Arc::new(list);
                }
                c.initiate_file_copy(descs)
            })
        }
        ClipboardCommand::FormatData { kind, data } => submit_data(stage, kind, Some(data)),
        ClipboardCommand::FormatDataFailed(kind) => submit_data(stage, kind, None),
        ClipboardCommand::Request(kind) => apply(stage, |c| {
            let Some(b) = backend(c) else {
                return Ok(Vec::new().into());
            };
            let Some((id, wire)) = b.remote.get(kind) else {
                b.emit(ClipboardEvent::DataFailed(kind));
                return Ok(Vec::new().into());
            };
            b.pending_paste.push_back(wire);
            c.initiate_paste(ClipboardFormatId::new(id))
        }),
    }
}

fn submit_data(stage: &mut ActiveStage, kind: ClipKind, data: Option<Vec<u8>>) -> Vec<u8> {
    apply(stage, |c| {
        let wire = backend(c).and_then(|b| {
            let pos = b.pending_server.iter().position(|w| w.kind() == kind)?;
            Some(b.pending_server.remove(pos))
        });
        let resp = match (wire, data) {
            (Some(w), Some(d)) => match convert::to_wire(w, &d) {
                Ok(bytes) => OwnedFormatDataResponse::new_data(bytes),
                Err(e) => {
                    warn!("clipboard: {e}");
                    OwnedFormatDataResponse::new_error()
                }
            },
            (Some(_), None) => OwnedFormatDataResponse::new_error(),
            (None, _) => {
                debug!(
                    ?kind,
                    "clipboard data without a pending server request; dropped"
                );
                return Ok(Vec::new().into());
            }
        };
        c.submit_format_data(resp)
    })
}
