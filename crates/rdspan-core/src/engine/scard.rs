//! Smart card redirection (MS-RDPESC) on top of PC/SC.
//!
//! "Smart cards or Windows Hello for Business" in the Local Resources tab of mstsc: the
//! local card reader is announced as an RDPDR smart card device and the server runs its
//! WinSCard calls against it. The call set is decoded by `ironrdp-rdpdr` into
//! [`ScardCall`]; [`ScardBackend`] answers each one using a [`PcscApi`] (the real one is
//! [`real::RealPcsc`] over libpcsclite / `pcscd`, tests use [`fake::FakePcsc`]).
//!
//! # Calls
//!
//! The crate decodes every `SCARD_IOCTL_*` and can encode a typed reply for each of them
//! except the reader/group administration calls, which only have the code-only
//! `Long_Return`. This module answers all of them:
//!
//! | call | handling |
//! |---|---|
//! | EstablishContext, ReleaseContext, IsValidContext, Cancel | handle table, `SCardCancel` |
//! | ListReaders (A/W), ListReaderGroups (A/W) | PC/SC list; group list is `SCard$DefaultReaders` |
//! | GetStatusChange (A/W) | worker thread (see below) |
//! | LocateCards, LocateCardsByATR (A/W) | status snapshot on a worker; ATR masks matched here, card *names* are not (no card database), so `LocateCards` never reports `ATRMATCH` |
//! | Connect (A/W), Reconnect, Disconnect, Begin/EndTransaction | worker thread, handle table |
//! | Transmit, Control, Status (A/W), State, GetAttrib, SetAttrib | worker thread |
//! | GetTransmitCount | counted here per card handle |
//! | GetDeviceTypeId | reader must exist, answer `SCARD_READER_TYPE_USB` |
//! | ReadCache (A/W) | `SCARD_W_CACHE_ITEM_NOT_FOUND`; WriteCache succeeds without storing |
//! | GetReaderIcon | `SCARD_E_FILE_NOT_FOUND` |
//! | AccessStartedEvent, ReleaseStartedEvent | success at once (the resource manager is `pcscd`; an absent daemon shows up as `SCARD_E_NO_SERVICE` on EstablishContext) |
//! | Introduce/Forget reader or group, Add/RemoveReaderToGroup | `SCARD_E_UNSUPPORTED_FEATURE` (the local reader database is not writable from the server) |
//!
//! Every request gets a completion: PC/SC errors become the `ReturnCode` of the typed reply
//! (status stays `STATUS_SUCCESS`, per MS-RDPESC 3.1.4), an output that does not fit the
//! server's buffer becomes `STATUS_BUFFER_TOO_SMALL`, and a panic inside a worker becomes
//! `STATUS_UNSUCCESSFUL`.
//!
//! # Asynchrony
//!
//! The RDP session task must never wait for a card. Everything that can block (a
//! `GetStatusChange` the server parks for minutes, `Transmit` of an RSA signature,
//! `BeginTransaction` against another client) runs on its own short-lived thread, exactly
//! like the Windows backend of `ironrdp-rdpdr-native`: [`ScardBackend::handle_call`]
//! returns no completion, the worker pushes the finished `DeviceControlResponse` on a
//! queue and calls the `notify` hook. The hook (see `rdpdr.rs`) posts an
//! [`InternalCommand::WithStage`](super::channels::InternalCommand) that runs
//! `Rdpdr::poll_deferred_messages` on the session task, which drains the queue
//! ([`ScardBackend::poll`]) through `RdpdrBackend::poll_deferred_messages`.
//! `Cancel` flags the pending operations of the context and calls `SCardCancel`;
//! `ReleaseContext`, a new RDPDR sequence ([`ScardBackend::reset`]) and dropping the
//! backend do the same and then release every context and card on a cleanup thread.
//! Completions of a previous sequence are dropped by an epoch check.
//!
//! # Handles
//!
//! `SCARDCONTEXT` / `SCARDHANDLE` on the wire are 8-byte ids minted by the
//! [`PcscApi`]; the backend checks that a handle belongs to the context it is presented
//! with, so a server cannot use a card through a foreign context.
//!
//! # Not covered
//!
//! Smart card **logon at connect time** (NLA/CredSSP with a certificate) is out of scope:
//! it needs the connector's `Credentials::SmartCard` with an in-memory private key, which
//! PC/SC cannot export. Redirection is for use *inside* the session.

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use ironrdp_core::Encode as _;
use ironrdp_pdu::PduResult;
use ironrdp_pdu::utils::{CharacterSet, encoded_multistring_len};
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{DeviceControlRequest, DeviceControlResponse, NtStatus};
use ironrdp_rdpdr::pdu::esc::{
    self, CardProtocol, CardStateFlags, ConnectCall, ConnectReturn, ContextCall, ControlCall,
    ControlReturn, EstablishContextCall, EstablishContextReturn, GetAttribCall, GetAttribReturn,
    GetDeviceTypeIdCall, GetDeviceTypeIdReturn, GetReaderIconCall, GetReaderIconReturn,
    GetStatusChangeCall, GetStatusChangeReturn, GetTransmitCountCall, GetTransmitCountReturn,
    HCardAndDispositionCall, ListReaderGroupsCall, ListReadersCall, ListReadersReturn,
    LocateCardsAtrMask, LongReturn, ReadCacheCall, ReadCacheReturn, ReaderState,
    ReaderStateCommonCall, ReconnectCall, ReconnectReturn, ReturnCode, SCardIORequest, ScardCall,
    ScardContext, ScardHandle, ScardIoCtlCode, SetAttribCall, StateCall, StateReturn, StatusCall,
    StatusReturn, TransmitCall, TransmitReturn, rpce,
};
use ironrdp_svc::SvcMessage;
use tracing::warn;

pub mod api;
pub mod fake;
pub mod real;

#[cfg(test)]
mod tests;

pub use api::{PcscApi, PcscResult};
pub use fake::FakePcsc;
pub use real::RealPcsc;

use api::{
    CardId, CtxId, Disposition, MAX_RECV, ProtocolMask, ReaderQuery, ReaderUpdate, ShareMode, state,
};

/// `SCARD_AUTOALLOCATE`: the caller lets the resource manager size the buffer.
const AUTOALLOCATE: u32 = 0xFFFF_FFFF;
/// `INFINITE` timeout of `GetStatusChange`.
const INFINITE: u32 = 0xFFFF_FFFF;
/// MS-RDPESC limit of `GetAttrib_Return`.
const MAX_ATTR: usize = 65_536;
/// How long `reset` waits for the cleanup thread.
const CLEANUP_WAIT: Duration = Duration::from_millis(250);
/// Most operations in flight at once; further ones fail with `SCARD_E_NO_MEMORY`.
const MAX_PENDING: usize = 64;
/// Most readers one `GetStatusChange` / `LocateCards` may name.
const MAX_READERS: usize = 1024;
/// `SCARD_READER_TYPE_USB`.
const READER_TYPE_USB: u32 = 0x20;
/// The one reader group offered.
const DEFAULT_GROUP: &str = "SCard$DefaultReaders";
/// Group names that select every reader.
const ALL_GROUPS: [&str; 4] = [
    "SCard$AllReaders",
    "SCard$DefaultReaders",
    "SCard$LocalReaders",
    "SCard$SystemReaders",
];

type Req = DeviceControlRequest<ScardIoCtlCode>;
type Resp = DeviceControlResponse;
/// Called (from any thread) after a worker queued a completion.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------------

#[derive(Debug)]
struct CardEntry {
    ctx: CtxId,
    transmits: u32,
    /// Active protocol (`None` for direct connections).
    protocol: Option<api::Protocol>,
}

#[derive(Debug, Default)]
struct Tables {
    contexts: HashSet<CtxId>,
    cards: HashMap<CardId, CardEntry>,
}

struct Done {
    op: u64,
    epoch: u64,
    resp: Resp,
}

struct Shared {
    api: Arc<dyn PcscApi>,
    tables: Mutex<Tables>,
    done: Mutex<Vec<Done>>,
    notify: Notify,
    /// Worker threads still running, across epochs: bounds blocked threads.
    live: AtomicUsize,
}

/// Decrements [`Shared::live`] when a worker ends, however it ends.
struct LiveGuard(Arc<Shared>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Shared {
    /// Forget a context and its cards, then release them in PC/SC. The tables are only
    /// touched here, on the thread that does the release.
    fn release_context(&self, ctx: CtxId) -> ReturnCode {
        let cards: Vec<CardId> = {
            let mut t = lock(&self.tables);
            t.contexts.remove(&ctx);
            let ids: Vec<CardId> = t
                .cards
                .iter()
                .filter(|(_, e)| e.ctx == ctx)
                .map(|(id, _)| *id)
                .collect();
            for id in &ids {
                t.cards.remove(id);
            }
            ids
        };
        let _ = self.api.cancel(ctx);
        for card in cards {
            let _ = self.api.disconnect(card, Disposition::Leave);
        }
        result_code(self.api.release(ctx))
    }

    /// Disconnect a card. The handle is forgotten on success and also when the card or the
    /// service is gone (nothing is left to retry against).
    fn disconnect_card(&self, card: CardId, disp: Disposition) -> ReturnCode {
        let r = self.api.disconnect(card, disp);
        let gone = matches!(
            r,
            Ok(())
                | Err(ReturnCode::InvalidHandle
                    | ReturnCode::NoService
                    | ReturnCode::ServiceStopped
                    | ReturnCode::RemovedCard
                    | ReturnCode::ReaderUnavailable)
        );
        if gone {
            lock(&self.tables).cards.remove(&card);
        }
        result_code(r)
    }
}

/// Run `f` on a cleanup thread (inline if no thread can be started): used when a release
/// must happen although no worker slot is available.
fn cleanup_async(sh: &Arc<Shared>, f: impl Fn(&Shared) + Send + Sync + 'static) {
    let f = Arc::new(f);
    let (sh2, f2) = (Arc::clone(sh), Arc::clone(&f));
    if thread::Builder::new()
        .name("scard-cleanup".into())
        .spawn(move || f2(&sh2))
        .is_err()
    {
        f(sh);
    }
}

#[derive(Debug)]
struct Pending {
    ctx: Option<CtxId>,
    cancel: Arc<AtomicBool>,
}

/// The MS-RDPESC server side of the redirected reader, answered with PC/SC.
pub struct ScardBackend {
    shared: Arc<Shared>,
    epoch: u64,
    next_op: u64,
    pending: HashMap<u64, Pending>,
}

impl std::fmt::Debug for ScardBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScardBackend")
            .field("epoch", &self.epoch)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

fn ctx_id(c: ScardContext) -> CtxId {
    u64::try_from(c.native()).unwrap_or(0)
}

fn ctx_wire(id: CtxId) -> ScardContext {
    ScardContext::from_native(usize::try_from(id).unwrap_or(0))
}

fn card_id(h: &ScardHandle) -> CardId {
    u64::try_from(h.native()).unwrap_or(0)
}

fn card_wire(ctx: ScardContext, id: CardId) -> ScardHandle {
    ScardHandle::from_native(ctx, usize::try_from(id).unwrap_or(0))
}

impl ScardBackend {
    /// New backend over `api`. `notify` is invoked from worker threads whenever a
    /// completion is ready to be drained with [`Self::poll`].
    pub fn new(api: Arc<dyn PcscApi>, notify: Notify) -> Self {
        Self {
            shared: Arc::new(Shared {
                api,
                tables: Mutex::new(Tables::default()),
                done: Mutex::new(Vec::new()),
                notify,
                live: AtomicUsize::new(0),
            }),
            epoch: 0,
            next_op: 1,
            pending: HashMap::new(),
        }
    }

    /// Number of operations still running on worker threads.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Completions that workers finished since the last call.
    pub fn poll(&mut self) -> Vec<Resp> {
        let ready = std::mem::take(&mut *lock(&self.shared.done));
        let mut out = Vec::with_capacity(ready.len());
        for d in ready {
            if d.epoch != self.epoch {
                continue;
            }
            self.pending.remove(&d.op);
            out.push(d.resp);
        }
        out
    }

    /// Start of a new RDPDR sequence or end of the session: cancel everything running,
    /// forget all handles and release them on a cleanup thread.
    pub fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        for p in self.pending.values() {
            p.cancel.store(true, Ordering::Release);
        }
        self.pending.clear();
        lock(&self.shared.done).clear();
        let (ctxs, cards) = {
            let mut t = lock(&self.shared.tables);
            let ctxs: Vec<CtxId> = t.contexts.drain().collect();
            let cards: Vec<CardId> = t.cards.drain().map(|(id, _)| id).collect();
            (ctxs, cards)
        };
        if ctxs.is_empty() && cards.is_empty() {
            return;
        }
        let api = Arc::clone(&self.shared.api);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let spawned = thread::Builder::new()
            .name("scard-cleanup".into())
            .spawn(move || {
                for c in &ctxs {
                    let _ = api.cancel(*c);
                }
                for c in cards {
                    let _ = api.disconnect(c, Disposition::Leave);
                }
                for c in ctxs {
                    let _ = api.release(c);
                }
                let _ = tx.send(());
            });
        match spawned {
            // Give the release a moment so a new session's first Connect does not meet the
            // old exclusive connection.
            Ok(_) => {
                let _ = rx.recv_timeout(CLEANUP_WAIT);
            }
            Err(e) => warn!(error = %e, "cannot start the smart card cleanup thread"),
        }
    }

    /// `RdpdrBackend::handle_scard_call`: completions ready now, as channel messages.
    pub fn handle_scard_call(&mut self, req: Req, call: ScardCall) -> PduResult<Vec<SvcMessage>> {
        Ok(self
            .handle_call(req, call)
            .into_iter()
            .map(into_svc)
            .collect())
    }

    /// `RdpdrBackend::poll_deferred_messages` for the smart card device.
    pub fn poll_deferred(&mut self) -> Vec<SvcMessage> {
        self.poll().into_iter().map(into_svc).collect()
    }

    /// Answer one decoded call. Returns the completions available immediately; the others
    /// arrive through [`Self::poll`].
    pub fn handle_call(&mut self, req: Req, call: ScardCall) -> Vec<Resp> {
        let ioctl = req.io_control_code;
        if ioctl == ScardIoCtlCode::ReleaseTartedEvent {
            return vec![long(req, ReturnCode::Success)];
        }
        let err = call.clone();
        match call {
            ScardCall::AccessStartedEventCall(_) => vec![long(req, ReturnCode::Success)],
            ScardCall::EstablishContextCall(c) => vec![self.establish_context(req, &err, &c)],
            ScardCall::ListReaderGroupsCall(c) => vec![self.list_groups(req, &err, ioctl, &c)],
            ScardCall::ListReadersCall(c) => self.list_readers(req, &err, ioctl, &c),
            ScardCall::GetStatusChangeCall(c) => self.get_status_change(req, &err, c),
            ScardCall::LocateCardsCall(c) => self.locate(req, &err, c.context, c.states, None),
            ScardCall::LocateCardsByAtrCall(c) => {
                self.locate(req, &err, c.context, c.states, Some(c.atr_masks))
            }
            ScardCall::ConnectCall(c) => self.connect(req, &err, c),
            ScardCall::ReconnectCall(c) => self.reconnect(req, &err, &c),
            ScardCall::HCardAndDispositionCall(c) => self.hcard(req, &err, ioctl, &c),
            ScardCall::TransmitCall(c) => self.transmit(req, &err, c),
            ScardCall::StatusCall(c) => self.status(req, &err, ioctl, &c),
            ScardCall::StateCall(c) => self.state(req, &err, &c),
            ScardCall::ContextCall(c) => self.context_call(req, &err, ioctl, &c),
            ScardCall::ControlCall(c) => self.control(req, &err, c),
            ScardCall::GetAttribCall(c) => self.get_attrib(req, &err, &c),
            ScardCall::SetAttribCall(c) => self.set_attrib(req, &err, c),
            ScardCall::GetTransmitCountCall(c) => vec![self.transmit_count(req, &err, &c)],
            ScardCall::GetDeviceTypeIdCall(c) => self.device_type(req, &err, &c),
            ScardCall::ReadCacheCall(c) => vec![self.read_cache(req, &err, &c)],
            ScardCall::WriteCacheCall(c) => {
                vec![match self.ctx(c.common.context) {
                    Ok(_) => long(req, ReturnCode::Success),
                    Err(code) => err.error_response(req, code),
                }]
            }
            ScardCall::GetReaderIconCall(c) => vec![self.reader_icon(req, &err, &c)],
            ScardCall::ContextAndStringCall(c) => vec![self.admin(req, &err, c.context)],
            ScardCall::ContextAndTwoStringCall(c) => vec![self.admin(req, &err, c.context)],
            ScardCall::Unsupported => {
                vec![err.error_response(req, ReturnCode::UnsupportedFeature)]
            }
        }
    }

    // ---- handle checks -------------------------------------------------------------

    fn ctx(&self, c: ScardContext) -> Result<CtxId, ReturnCode> {
        let id = ctx_id(c);
        if lock(&self.shared.tables).contexts.contains(&id) {
            Ok(id)
        } else {
            Err(ReturnCode::InvalidHandle)
        }
    }

    fn card(&self, h: &ScardHandle) -> Result<(CtxId, CardId), ReturnCode> {
        let id = card_id(h);
        let t = lock(&self.shared.tables);
        match t.cards.get(&id) {
            Some(e) if e.ctx == ctx_id(h.context()) => Ok((e.ctx, id)),
            _ => Err(ReturnCode::InvalidHandle),
        }
    }

    // ---- worker plumbing -----------------------------------------------------------

    /// Run `work` on a worker thread; its response is queued for [`Self::poll`]. `err`
    /// shapes the reply when the operation cannot be started or the worker panics.
    fn defer<F>(&mut self, req: Req, err: &ScardCall, ctx: Option<CtxId>, work: F) -> Vec<Resp>
    where
        F: FnOnce(&Shared, &AtomicBool, Req) -> Resp + Send + 'static,
    {
        match self.try_defer(req, err, ctx, work) {
            Ok(()) => Vec::new(),
            Err((req, code)) => vec![err.error_response(req, code)],
        }
    }

    /// Like [`Self::defer`], but hands the request back when no worker could be started.
    fn try_defer<F>(
        &mut self,
        req: Req,
        err: &ScardCall,
        ctx: Option<CtxId>,
        work: F,
    ) -> Result<(), (Req, ReturnCode)>
    where
        F: FnOnce(&Shared, &AtomicBool, Req) -> Resp + Send + 'static,
    {
        // Counts workers of every epoch, so resets cannot pile up blocked threads.
        if self.shared.live.fetch_add(1, Ordering::AcqRel) >= MAX_PENDING {
            self.shared.live.fetch_sub(1, Ordering::AcqRel);
            warn!("too many smart card operations in flight");
            return Err((req, ReturnCode::NoMemory));
        }
        let op = self.next_op;
        self.next_op = self.next_op.wrapping_add(1).max(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&self.shared);
        let guard = LiveGuard(Arc::clone(&self.shared));
        let epoch = self.epoch;
        let flag = Arc::clone(&cancel);
        let backup = req.clone();
        let for_panic = (err.clone(), req.clone());
        let spawned = thread::Builder::new()
            .name("scard-op".into())
            .spawn(move || {
                let _guard = guard;
                let resp = catch_unwind(AssertUnwindSafe(|| work(&shared, &flag, req)))
                    .unwrap_or_else(|_| {
                        warn!("smart card worker panicked");
                        for_panic
                            .0
                            .error_response(for_panic.1, ReturnCode::InternalError)
                    });
                lock(&shared.done).push(Done { op, epoch, resp });
                (shared.notify)();
            });
        match spawned {
            Ok(_) => {
                self.pending.insert(op, Pending { ctx, cancel });
                Ok(())
            }
            Err(e) => {
                // The closure (and its guard) was dropped with the failed spawn.
                warn!(error = %e, "cannot start a smart card worker");
                Err((backup, ReturnCode::InternalError))
            }
        }
    }

    fn cancel_ctx(&self, ctx: CtxId) {
        for p in self.pending.values() {
            if p.ctx == Some(ctx) {
                p.cancel.store(true, Ordering::Release);
            }
        }
    }

    // ---- context management ---------------------------------------------------------

    fn establish_context(&mut self, req: Req, err: &ScardCall, c: &EstablishContextCall) -> Resp {
        let probe = EstablishContextReturn::new(ReturnCode::Success, ctx_wire(0));
        if probe.size() > usize_from(req.output_buffer_length) {
            return buffer_too_small(req);
        }
        match self.shared.api.establish(c.scope) {
            Ok(id) => {
                lock(&self.shared.tables).contexts.insert(id);
                rpce_resp(
                    req,
                    EstablishContextReturn::new(ReturnCode::Success, ctx_wire(id)),
                )
            }
            Err(code) => err.error_response(req, code),
        }
    }

    fn context_call(
        &mut self,
        req: Req,
        err: &ScardCall,
        ioctl: ScardIoCtlCode,
        c: &ContextCall,
    ) -> Vec<Resp> {
        let ctx = match self.ctx(c.context) {
            Ok(id) => id,
            Err(code) => return vec![err.error_response(req, code)],
        };
        match ioctl {
            ScardIoCtlCode::IsValidContext => self.defer(req, err, Some(ctx), move |sh, _, req| {
                long(req, result_code(sh.api.is_valid(ctx)))
            }),
            ScardIoCtlCode::Cancel => {
                self.cancel_ctx(ctx);
                let code = result_code(self.shared.api.cancel(ctx));
                vec![long(req, code)]
            }
            ScardIoCtlCode::ReleaseContext => {
                self.cancel_ctx(ctx);
                // The tables are cleared by the release itself; if no worker is available
                // it still runs, on a cleanup thread.
                match self.try_defer(req, err, None, move |sh, _, req| {
                    long(req, sh.release_context(ctx))
                }) {
                    Ok(()) => Vec::new(),
                    Err((req, _)) => {
                        cleanup_async(&self.shared, move |sh| {
                            sh.release_context(ctx);
                        });
                        vec![long(req, ReturnCode::Success)]
                    }
                }
            }
            _ => vec![long(req, ReturnCode::UnsupportedFeature)],
        }
    }

    // ---- readers ---------------------------------------------------------------------

    fn list_groups(
        &self,
        req: Req,
        err: &ScardCall,
        ioctl: ScardIoCtlCode,
        c: &ListReaderGroupsCall,
    ) -> Resp {
        if let Err(code) = self.ctx(c.context) {
            return err.error_response(req, code);
        }
        let cs = if ioctl == ScardIoCtlCode::ListReaderGroupsA {
            CharacterSet::Ansi
        } else {
            CharacterSet::Unicode
        };
        finish_list(
            req,
            c.groups_is_null,
            c.groups_size,
            vec![DEFAULT_GROUP.to_owned()],
            cs,
        )
    }

    fn list_readers(
        &mut self,
        req: Req,
        err: &ScardCall,
        ioctl: ScardIoCtlCode,
        c: &ListReadersCall,
    ) -> Vec<Resp> {
        let ctx = match self.ctx(c.context) {
            Ok(id) => id,
            Err(code) => return vec![err.error_response(req, code)],
        };
        let cs = if ioctl == ScardIoCtlCode::ListReadersA {
            CharacterSet::Ansi
        } else {
            CharacterSet::Unicode
        };
        let known_group = c.groups.is_empty()
            || c.groups
                .iter()
                .any(|g| ALL_GROUPS.iter().any(|a| a.eq_ignore_ascii_case(g)));
        if !known_group {
            return vec![err.error_response(req, ReturnCode::NoReadersAvailable)];
        }
        let (is_null, size) = (c.readers_is_null, c.readers_size);
        let bad = err.clone();
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            match sh.api.list_readers(ctx) {
                Ok(v) => finish_list(req, is_null, size, v, cs),
                Err(code) => bad.error_response(req, code),
            }
        })
    }

    fn device_type(&mut self, req: Req, err: &ScardCall, c: &GetDeviceTypeIdCall) -> Vec<Resp> {
        let ctx = match self.ctx(c.context) {
            Ok(id) => id,
            Err(code) => return vec![err.error_response(req, code)],
        };
        let name = c.reader_name.clone();
        let bad = err.clone();
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            match sh.api.list_readers(ctx) {
                Ok(v) if v.contains(&name) => rpce_resp(
                    req,
                    GetDeviceTypeIdReturn::new(ReturnCode::Success, READER_TYPE_USB),
                ),
                Ok(_) => bad.error_response(req, ReturnCode::UnknownReader),
                Err(code) => bad.error_response(req, code),
            }
        })
    }

    fn read_cache(&self, req: Req, err: &ScardCall, c: &ReadCacheCall) -> Resp {
        match self.ctx(c.common.context) {
            Ok(_) => rpce_resp(
                req,
                ReadCacheReturn::data_probe(ReturnCode::CacheItemNotFound, 0),
            ),
            Err(code) => err.error_response(req, code),
        }
    }

    fn reader_icon(&self, req: Req, err: &ScardCall, c: &GetReaderIconCall) -> Resp {
        match self.ctx(c.context) {
            Ok(_) => rpce_resp(
                req,
                GetReaderIconReturn::new(ReturnCode::FileNotFound, Vec::new()),
            ),
            Err(code) => err.error_response(req, code),
        }
    }

    fn admin(&self, req: Req, err: &ScardCall, context: ScardContext) -> Resp {
        match self.ctx(context) {
            Ok(_) => long(req, ReturnCode::UnsupportedFeature),
            Err(code) => err.error_response(req, code),
        }
    }

    // ---- status change -----------------------------------------------------------------

    fn get_status_change(
        &mut self,
        req: Req,
        err: &ScardCall,
        c: GetStatusChangeCall,
    ) -> Vec<Resp> {
        let ctx = match self.ctx(c.context) {
            Ok(id) => id,
            Err(code) => return vec![err.error_response(req, code)],
        };
        if c.states.len() > MAX_READERS {
            return vec![err.error_response(req, ReturnCode::InvalidParameter)];
        }
        let timeout = (c.timeout != INFINITE).then(|| Duration::from_millis(u64::from(c.timeout)));
        let query = queries(&c.states);
        self.defer(req, err, Some(ctx), move |sh, cancel, req| {
            match sh.api.get_status_change(ctx, timeout, &query, cancel) {
                Ok(updates) => gsc_response(req, &c.states, &updates, None, false),
                Err(ReturnCode::Timeout) => gsc_timeout(req, &c.states),
                Err(code) => rpce_resp(req, GetStatusChangeReturn::new(code, Vec::new())),
            }
        })
    }

    fn locate(
        &mut self,
        req: Req,
        err: &ScardCall,
        context: ScardContext,
        states: Vec<ReaderState>,
        masks: Option<Vec<LocateCardsAtrMask>>,
    ) -> Vec<Resp> {
        let ctx = match self.ctx(context) {
            Ok(id) => id,
            Err(code) => return vec![err.error_response(req, code)],
        };
        if states.len() > MAX_READERS {
            return vec![err.error_response(req, ReturnCode::InvalidParameter)];
        }
        // Ask for the current state of every reader: UNAWARE returns at once.
        let query: Vec<ReaderQuery> = states
            .iter()
            .map(|s| ReaderQuery {
                name: s.reader.clone(),
                current_state: state::UNAWARE,
            })
            .collect();
        self.defer(req, err, Some(ctx), move |sh, cancel, req| {
            match sh
                .api
                .get_status_change(ctx, Some(Duration::ZERO), &query, cancel)
            {
                Ok(updates) => gsc_response(req, &states, &updates, masks.as_deref(), true),
                Err(ReturnCode::Timeout) => gsc_timeout(req, &states),
                Err(code) => rpce_resp(req, GetStatusChangeReturn::new(code, Vec::new())),
            }
        })
    }

    // ---- cards -----------------------------------------------------------------------

    fn connect(&mut self, req: Req, err: &ScardCall, c: ConnectCall) -> Vec<Resp> {
        let ctx = match self.ctx(c.common.context) {
            Ok(id) => id,
            Err(code) => return vec![err.error_response(req, code)],
        };
        let Some(share) = ShareMode::from_wire(c.common.share_mode) else {
            return vec![err.error_response(req, ReturnCode::InvalidValue)];
        };
        let mask = ProtocolMask::from_wire(c.common.preferred_protocols.bits());
        let wire_ctx = c.common.context;
        // The reply has a fixed size: refuse before connecting, so a reply that cannot be
        // delivered never leaves a connected card behind.
        let probe = ConnectReturn::new(
            ReturnCode::Success,
            card_wire(wire_ctx, 0),
            CardProtocol::SCARD_PROTOCOL_UNDEFINED,
        );
        if probe.size() > usize_from(req.output_buffer_length) {
            return vec![buffer_too_small(req)];
        }
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            let fail = |req: Req, code: ReturnCode| {
                rpce_resp(
                    req,
                    ConnectReturn::new(
                        code,
                        ScardHandle::empty(),
                        CardProtocol::SCARD_PROTOCOL_UNDEFINED,
                    ),
                )
            };
            match sh.api.connect(ctx, &c.reader, share, mask) {
                Ok(conn) => {
                    let mut t = lock(&sh.tables);
                    if !t.contexts.contains(&ctx) {
                        drop(t);
                        let _ = sh.api.disconnect(conn.card, Disposition::Leave);
                        return fail(req, ReturnCode::InvalidHandle);
                    }
                    t.cards.insert(
                        conn.card,
                        CardEntry {
                            ctx,
                            transmits: 0,
                            protocol: conn.protocol,
                        },
                    );
                    drop(t);
                    rpce_resp(
                        req,
                        ConnectReturn::new(
                            ReturnCode::Success,
                            card_wire(wire_ctx, conn.card),
                            protocol_wire(conn.protocol),
                        ),
                    )
                }
                Err(code) => fail(req, code),
            }
        })
    }

    fn reconnect(&mut self, req: Req, err: &ScardCall, c: &ReconnectCall) -> Vec<Resp> {
        let (ctx, card) = match self.card(&c.handle) {
            Ok(v) => v,
            Err(code) => return vec![err.error_response(req, code)],
        };
        let (Some(share), Some(init)) = (
            ShareMode::from_wire(c.share_mode),
            Disposition::from_wire(c.initialization),
        ) else {
            return vec![err.error_response(req, ReturnCode::InvalidValue)];
        };
        let mask = ProtocolMask::from_wire(c.preferred_protocols.bits());
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            match sh.api.reconnect(card, share, mask, init) {
                Ok(p) => {
                    if let Some(e) = lock(&sh.tables).cards.get_mut(&card) {
                        e.protocol = p;
                    }
                    rpce_resp(
                        req,
                        ReconnectReturn::new(ReturnCode::Success, protocol_wire(p)),
                    )
                }
                Err(code) => rpce_resp(
                    req,
                    ReconnectReturn::new(code, CardProtocol::SCARD_PROTOCOL_UNDEFINED),
                ),
            }
        })
    }

    fn hcard(
        &mut self,
        req: Req,
        err: &ScardCall,
        ioctl: ScardIoCtlCode,
        c: &HCardAndDispositionCall,
    ) -> Vec<Resp> {
        let (ctx, card) = match self.card(&c.handle) {
            Ok(v) => v,
            Err(code) => return vec![err.error_response(req, code)],
        };
        let Some(disp) = Disposition::from_wire(c.disposition) else {
            return vec![err.error_response(req, ReturnCode::InvalidValue)];
        };
        let work = move |sh: &Shared, _: &AtomicBool, req: Req| {
            let r = match ioctl {
                ScardIoCtlCode::BeginTransaction => sh.api.begin_transaction(card),
                ScardIoCtlCode::EndTransaction => sh.api.end_transaction(card, disp),
                ScardIoCtlCode::Disconnect => match sh.disconnect_card(card, disp) {
                    ReturnCode::Success => Ok(()),
                    code => Err(code),
                },
                _ => Err(ReturnCode::UnsupportedFeature),
            };
            long(req, result_code(r))
        };
        match self.try_defer(req, err, Some(ctx), work) {
            Ok(()) => Vec::new(),
            Err((req, _)) if ioctl == ScardIoCtlCode::Disconnect => {
                // No worker: the disconnect still has to happen, so the handle is not
                // forgotten before PC/SC released it.
                cleanup_async(&self.shared, move |sh| {
                    sh.disconnect_card(card, disp);
                });
                vec![long(req, ReturnCode::Success)]
            }
            Err((req, code)) => vec![err.error_response(req, code)],
        }
    }

    fn transmit(&mut self, req: Req, err: &ScardCall, c: TransmitCall) -> Vec<Resp> {
        let (ctx, card) = match self.card(&c.handle) {
            Ok(v) => v,
            Err(code) => return vec![err.error_response(req, code)],
        };
        let mut cap = match usize_from(c.recv_length) {
            0 => MAX_RECV,
            n => n.min(MAX_RECV),
        };
        // Never ask the card for more than the reply can carry: a reply that does not fit
        // would be BUFFER_TOO_SMALL after the APDU already ran. (Residual corner: a response
        // larger than the caller's buffer is `InsufficientBuffer` after execution, as with
        // Windows; the server's retry executes the command again.)
        let overhead = TransmitReturn::new(
            ReturnCode::Success,
            c.recv_pci.as_ref().map(|_| SCardIORequest {
                protocol: CardProtocol::SCARD_PROTOCOL_UNDEFINED,
                extra_bytes_length: 0,
                extra_bytes: Vec::new(),
            }),
            Vec::new(),
        )
        .size()
            + 8;
        cap = cap.min(usize_from(req.output_buffer_length).saturating_sub(overhead));
        if cap < 2 {
            return vec![buffer_too_small(req)];
        }
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            let active = lock(&sh.tables).cards.get(&card).and_then(|e| e.protocol);
            if let Some(a) = active
                && c.send_pci.protocol.bits() != a.to_wire()
            {
                return rpce_resp(
                    req,
                    TransmitReturn::recv_probe(ReturnCode::ProtoMismatch, None, 0),
                );
            }
            match sh.api.transmit(card, &c.send_buffer, cap) {
                Ok(data) => {
                    if let Some(e) = lock(&sh.tables).cards.get_mut(&card) {
                        e.transmits = e.transmits.saturating_add(1);
                    }
                    let pci = c.recv_pci.as_ref().map(|_| SCardIORequest {
                        protocol: protocol_wire(active),
                        extra_bytes_length: 0,
                        extra_bytes: Vec::new(),
                    });
                    rpce_resp(req, TransmitReturn::new(ReturnCode::Success, pci, data))
                }
                Err((code, need)) => {
                    let need = if code == ReturnCode::InsufficientBuffer {
                        u32::try_from(need.min(MAX_RECV)).unwrap_or(0)
                    } else {
                        0
                    };
                    rpce_resp(req, TransmitReturn::recv_probe(code, None, need))
                }
            }
        })
    }

    fn status(
        &mut self,
        req: Req,
        err: &ScardCall,
        ioctl: ScardIoCtlCode,
        c: &StatusCall,
    ) -> Vec<Resp> {
        let (ctx, card) = match self.card(&c.handle) {
            Ok(v) => v,
            Err(code) => return vec![err.error_response(req, code)],
        };
        let (names_null, names_cap) = (c.reader_names_is_null, c.reader_length);
        let cs = if ioctl == ScardIoCtlCode::StatusA {
            CharacterSet::Ansi
        } else {
            CharacterSet::Unicode
        };
        let bad = err.clone();
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            match sh.api.status(card) {
                Ok(info) => finish_status(req, info, names_null, names_cap, cs),
                Err(code) => bad.error_response(req, code),
            }
        })
    }

    fn state(&mut self, req: Req, err: &ScardCall, c: &StateCall) -> Vec<Resp> {
        let (ctx, card) = match self.card(&c.handle) {
            Ok(v) => v,
            Err(code) => return vec![err.error_response(req, code)],
        };
        let (atr_null, atr_cap) = (c.atr_is_null, c.atr_length);
        let bad = err.clone();
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            match sh.api.status(card) {
                Ok(info) => finish_state(req, &info, atr_null, atr_cap),
                Err(code) => bad.error_response(req, code),
            }
        })
    }

    fn control(&mut self, req: Req, err: &ScardCall, c: ControlCall) -> Vec<Resp> {
        let (ctx, card) = match self.card(&c.handle) {
            Ok(v) => v,
            Err(code) => return vec![err.error_response(req, code)],
        };
        // The command always runs with the largest buffer, so the real response length is
        // known: it is compared with what the caller (and its reply buffer) can take, and
        // reported when it does not fit. The command is never repeated.
        let room = usize_from(req.output_buffer_length)
            .saturating_sub(ControlReturn::new(ReturnCode::Success, Vec::new()).size() + 8);
        let limit = usize_from(c.out_buffer_size).min(room);
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            match sh.api.control(card, c.control_code, &c.in_buffer, MAX_RECV) {
                Ok(data) if c.out_buffer_is_null => rpce_resp(
                    req,
                    ControlReturn::out_probe(ReturnCode::Success, len32(data.len())),
                ),
                Ok(data) if data.len() > limit => rpce_resp(
                    req,
                    ControlReturn::out_probe(ReturnCode::InsufficientBuffer, len32(data.len())),
                ),
                Ok(data) => rpce_resp(req, ControlReturn::new(ReturnCode::Success, data)),
                Err((code, need)) => {
                    let len = if code == ReturnCode::InsufficientBuffer {
                        len32(need)
                    } else {
                        0
                    };
                    rpce_resp(req, ControlReturn::out_probe(code, len))
                }
            }
        })
    }

    fn get_attrib(&mut self, req: Req, err: &ScardCall, c: &GetAttribCall) -> Vec<Resp> {
        let (ctx, card) = match self.card(&c.handle) {
            Ok(v) => v,
            Err(code) => return vec![err.error_response(req, code)],
        };
        let (attr, is_null, cap) = (c.attr_id, c.attr_is_null, c.attr_length);
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            match sh.api.get_attrib(card, attr) {
                Ok(data) if data.len() > MAX_ATTR => {
                    rpce_resp(req, GetAttribReturn::attr_probe(ReturnCode::NoMemory, 0))
                }
                Ok(data) => {
                    let len = len32(data.len());
                    if is_null || cap == 0 {
                        rpce_resp(req, GetAttribReturn::attr_probe(ReturnCode::Success, len))
                    } else if cap != AUTOALLOCATE && len > cap {
                        rpce_resp(
                            req,
                            GetAttribReturn::attr_probe(ReturnCode::InsufficientBuffer, len),
                        )
                    } else {
                        rpce_resp(req, GetAttribReturn::new(ReturnCode::Success, data))
                    }
                }
                Err(code) => rpce_resp(req, GetAttribReturn::attr_probe(code, 0)),
            }
        })
    }

    fn set_attrib(&mut self, req: Req, err: &ScardCall, c: SetAttribCall) -> Vec<Resp> {
        let (ctx, card) = match self.card(&c.handle) {
            Ok(v) => v,
            Err(code) => return vec![err.error_response(req, code)],
        };
        self.defer(req, err, Some(ctx), move |sh, _, req| {
            long(
                req,
                result_code(sh.api.set_attrib(card, c.attr_id, &c.attr)),
            )
        })
    }

    fn transmit_count(&self, req: Req, err: &ScardCall, c: &GetTransmitCountCall) -> Resp {
        match self.card(&c.handle) {
            Ok((_, card)) => {
                let n = lock(&self.shared.tables)
                    .cards
                    .get(&card)
                    .map_or(0, |e| e.transmits);
                rpce_resp(req, GetTransmitCountReturn::new(ReturnCode::Success, n))
            }
            Err(code) => err.error_response(req, code),
        }
    }
}

impl Drop for ScardBackend {
    fn drop(&mut self) {
        self.reset();
    }
}

// ---------------------------------------------------------------------------------
// Response construction
// ---------------------------------------------------------------------------------

fn into_svc(r: Resp) -> SvcMessage {
    SvcMessage::from(RdpdrPdu::DeviceControlResponse(r))
}

fn usize_from(v: u32) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

fn len32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn result_code(r: PcscResult<()>) -> ReturnCode {
    r.err().unwrap_or(ReturnCode::Success)
}

fn rpce_resp(req: Req, out: impl rpce::Encode + 'static) -> Resp {
    esc::complete_call(req, Box::new(out))
}

fn long(req: Req, code: ReturnCode) -> Resp {
    rpce_resp(req, LongReturn::new(code))
}

fn buffer_too_small(req: Req) -> Resp {
    DeviceControlResponse::new(req, NtStatus::BUFFER_TOO_SMALL, None)
}

fn protocol_wire(p: Option<api::Protocol>) -> CardProtocol {
    match p {
        Some(p) => CardProtocol::from_bits_retain(p.to_wire()),
        None => CardProtocol::SCARD_PROTOCOL_UNDEFINED,
    }
}

fn chars_of(v: &[String], cs: CharacterSet) -> u32 {
    let bytes = len32(encoded_multistring_len(v, cs));
    if cs == CharacterSet::Unicode {
        bytes / 2
    } else {
        bytes
    }
}

/// Reply of the list calls: length probe, `InsufficientBuffer` or the multistring.
fn finish_list(req: Req, is_null: bool, size_chars: u32, v: Vec<String>, cs: CharacterSet) -> Resp {
    let need_chars = chars_of(&v, cs);
    let need_bytes = len32(encoded_multistring_len(&v, cs));
    if is_null || size_chars == 0 {
        return rpce_resp(
            req,
            ListReadersReturn::probe(ReturnCode::Success, need_bytes, cs),
        );
    }
    if size_chars != AUTOALLOCATE && size_chars < need_chars {
        return rpce_resp(
            req,
            ListReadersReturn::probe(ReturnCode::InsufficientBuffer, need_bytes, cs),
        );
    }
    rpce_resp(req, ListReadersReturn::new(ReturnCode::Success, v, cs))
}

fn finish_status(
    req: Req,
    info: api::CardStatusInfo,
    names_null: bool,
    names_cap: u32,
    cs: CharacterSet,
) -> Resp {
    let names = vec![info.reader];
    let need_chars = chars_of(&names, cs);
    let need_bytes = len32(encoded_multistring_len(&names, cs));
    let proto = protocol_wire(info.protocol);
    let mut atr = [0u8; 32];
    let n = info.atr.len().min(32);
    atr[..n].copy_from_slice(&info.atr[..n]);
    let atr_len = len32(n);
    if names_null || names_cap == 0 || (names_cap != AUTOALLOCATE && names_cap < need_chars) {
        let code = if names_null || names_cap == 0 {
            ReturnCode::Success
        } else {
            ReturnCode::InsufficientBuffer
        };
        return rpce_resp(
            req,
            StatusReturn::names_probe(code, need_bytes, info.state, proto, atr, atr_len, cs),
        );
    }
    rpce_resp(
        req,
        StatusReturn::new(
            ReturnCode::Success,
            names,
            info.state,
            proto,
            atr,
            atr_len,
            cs,
        ),
    )
}

fn finish_state(req: Req, info: &api::CardStatusInfo, atr_null: bool, atr_cap: u32) -> Resp {
    let atr = &info.atr[..info.atr.len().min(36)];
    let need = len32(atr.len());
    let proto = protocol_wire(info.protocol);
    if atr_null || atr_cap == 0 {
        return rpce_resp(
            req,
            StateReturn::atr_probe(ReturnCode::Success, info.state, proto, need),
        );
    }
    if atr_cap < need {
        return rpce_resp(
            req,
            StateReturn::atr_probe(ReturnCode::InsufficientBuffer, info.state, proto, need),
        );
    }
    rpce_resp(
        req,
        StateReturn::new(ReturnCode::Success, info.state, proto, atr.to_vec()),
    )
}

fn queries(states: &[ReaderState]) -> Vec<ReaderQuery> {
    states
        .iter()
        .map(|s| ReaderQuery {
            name: s.reader.clone(),
            current_state: s.common.current_state.bits(),
        })
        .collect()
}

/// `true` when `atr` equals `mask.atr` under `mask.mask`.
fn atr_matches(atr: &[u8], mask: &LocateCardsAtrMask) -> bool {
    let len = usize_from(mask.atr_length).min(mask.atr.len());
    atr.len() == len
        && atr
            .iter()
            .zip(mask.atr.iter().zip(mask.mask.iter()))
            .all(|(a, (m_atr, m))| a & m == m_atr & m)
}

/// `SCARD_E_TIMEOUT` still carries the sampled states, like the Windows backend: nothing
/// changed, so each event state is the caller's current state without `CHANGED` (the
/// counters are kept).
fn gsc_timeout(req: Req, asked: &[ReaderState]) -> Resp {
    let out = asked
        .iter()
        .map(|a| {
            let mut c = a.common.clone();
            c.event_state =
                CardStateFlags::from_bits_retain(c.current_state.bits() & !state::CHANGED);
            c
        })
        .collect();
    rpce_resp(req, GetStatusChangeReturn::new(ReturnCode::Timeout, out))
}

/// Build the `GetStatusChange_Return`. For `LocateCards*` (`locate`), the state was
/// sampled with `UNAWARE`, so `CHANGED` is recomputed against the caller's
/// `current_state`, and with `masks` the ATRs are matched into `SCARD_STATE_ATRMATCH`.
fn gsc_response(
    req: Req,
    asked: &[ReaderState],
    updates: &[ReaderUpdate],
    locate: Option<&[LocateCardsAtrMask]>,
    is_locate: bool,
) -> Resp {
    let mut out = Vec::with_capacity(updates.len());
    for (a, u) in asked.iter().zip(updates) {
        let mut ev = u.event_state;
        if is_locate {
            ev &= !(state::CHANGED | state::ATRMATCH);
            if let Some(masks) = locate
                && ev & state::PRESENT != 0
                && masks.iter().any(|m| atr_matches(&u.atr, m))
            {
                ev |= state::ATRMATCH;
            }
            if ev != a.common.current_state.bits() {
                ev |= state::CHANGED;
            }
        }
        let mut atr = [0u8; 36];
        let n = u.atr.len().min(36);
        atr[..n].copy_from_slice(&u.atr[..n]);
        out.push(ReaderStateCommonCall {
            current_state: a.common.current_state,
            event_state: CardStateFlags::from_bits_retain(ev),
            atr_length: len32(n),
            atr,
        });
    }
    rpce_resp(req, GetStatusChangeReturn::new(ReturnCode::Success, out))
}
