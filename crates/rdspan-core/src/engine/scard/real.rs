//! [`PcscApi`] over the `pcsc` crate (libpcsclite, talking to `pcscd`).
//!
//! Design notes:
//!
//! * Contexts and cards live in id tables; ids are minted from a counter and are what the
//!   server sees as `SCARDCONTEXT` / `SCARDHANDLE`.
//! * pcsc-lite serialises calls of one context, so `get_status_change` (which may wait for
//!   minutes) runs on a short-lived **waiter context** of its own. Other calls on the main
//!   context are never blocked behind it, and `cancel` cancels the waiters.
//! * The `\\?PnP?\Notification` pseudo reader follows the Windows contract (a stale or
//!   `UNAWARE` counter is answered at once) on top of pcsc-lite's different PnP wait; see
//!   [`PnpCounter`].
//! * The wait is sliced (500 ms) so a `cancel` that races with the start of a wait is still
//!   noticed through the shared flag.
//! * RDP transactions span several IRPs, but `pcsc::Transaction` is a scope guard borrowing
//!   its `Card`. `CardInner` therefore keeps both in one heap slot and extends the guard's
//!   lifetime (the only `unsafe` in this module); the field order guarantees the guard is
//!   dropped (transaction ended) before the card.
//! * Windows `SCardControl` codes (`CTL_CODE(FILE_DEVICE_SMARTCARD, f, ..)`) are translated to
//!   the pcsc-lite `SCARD_CTL_CODE(f)` form.

use std::collections::HashMap;
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ironrdp_rdpdr::pdu::esc::{CardState, ReturnCode, Scope};
use pcsc::ffi::DWORD;
use pcsc::{
    Attribute, Card, Context, Disposition as PDisp, Protocols, ShareMode as PShare, Transaction,
};

use super::api::{
    CardId, CardStatusInfo, Connected, CtxId, Disposition, MAX_RECV, PNP_READER, PcscApi,
    PcscResult, Protocol, ProtocolMask, ReaderQuery, ReaderUpdate, ShareMode, SizedError, state,
};

/// Longest single wait handed to pcsc-lite; bounds the latency of a missed cancel.
/// Pause after a wake-up that reported nothing, so a misbehaving daemon cannot make the wait spin.
const SPIN_GUARD: Duration = Duration::from_millis(20);
const SLICE: Duration = Duration::from_millis(500);

/// Map a raw `SCARD_*` code (pcsc-lite and MS-RDPESC share the numeric space) to a
/// [`ReturnCode`]. Unknown codes become `UnknownError`.
pub fn return_code_from_u32(v: u32) -> ReturnCode {
    use ReturnCode as R;
    match v {
        0x0000_0000 => R::Success,
        0x8010_0001 => R::InternalError,
        0x8010_0002 => R::Cancelled,
        0x8010_0003 => R::InvalidHandle,
        0x8010_0004 => R::InvalidParameter,
        0x8010_0005 => R::InvalidTarget,
        0x8010_0006 => R::NoMemory,
        0x8010_0007 => R::WaitedTooLong,
        0x8010_0008 => R::InsufficientBuffer,
        0x8010_0009 => R::UnknownReader,
        0x8010_000A => R::Timeout,
        0x8010_000B => R::SharingViolation,
        0x8010_000C => R::NoSmartcard,
        0x8010_000D => R::UnknownCard,
        0x8010_000E => R::CantDispose,
        0x8010_000F => R::ProtoMismatch,
        0x8010_0010 => R::NotReady,
        0x8010_0011 => R::InvalidValue,
        0x8010_0012 => R::SystemCancelled,
        0x8010_0013 => R::CommError,
        0x8010_0015 => R::InvalidAtr,
        0x8010_0016 => R::NotTransacted,
        0x8010_0017 => R::ReaderUnavailable,
        0x8010_0018 => R::Shutdown,
        0x8010_0019 => R::PciTooSmall,
        0x8010_001A => R::ReaderUnsupported,
        0x8010_001B => R::DuplicateReader,
        0x8010_001C => R::CardUnsupported,
        0x8010_001D => R::NoService,
        0x8010_001E => R::ServiceStopped,
        0x8010_001F => R::Unexpected,
        0x8010_0020 => R::IccInstallation,
        0x8010_0021 => R::IccCreateorder,
        0x8010_0022 => R::UnsupportedFeature,
        0x8010_0023 => R::DirNotFound,
        0x8010_0024 => R::FileNotFound,
        0x8010_0025 => R::NoDir,
        0x8010_0026 => R::NoFile,
        0x8010_0027 => R::NoAccess,
        0x8010_0028 => R::WriteTooMany,
        0x8010_0029 => R::BadSeek,
        0x8010_002A => R::InvalidChv,
        0x8010_002B => R::UnknownResMsg,
        0x8010_002C => R::NoSuchCertificate,
        0x8010_002D => R::CertificateUnavailable,
        0x8010_002E => R::NoReadersAvailable,
        0x8010_002F => R::CommDataLost,
        0x8010_0030 => R::NoKeyContainer,
        0x8010_0031 => R::ServerTooBusy,
        0x8010_0032 => R::PinCacheExpired,
        0x8010_0033 => R::NoPinCache,
        0x8010_0034 => R::ReadOnlyCard,
        0x8010_0065 => R::UnsupportedCard,
        0x8010_0066 => R::UnresponsiveCard,
        0x8010_0067 => R::UnpoweredCard,
        0x8010_0068 => R::ResetCard,
        0x8010_0069 => R::RemovedCard,
        0x8010_006A => R::SecurityViolation,
        0x8010_006B => R::WrongChv,
        0x8010_006C => R::ChvBlocked,
        0x8010_006D => R::Eof,
        0x8010_006E => R::CancelledByUser,
        0x8010_006F => R::CardNotAuthenticated,
        0x8010_0070 => R::CacheItemNotFound,
        0x8010_0071 => R::CacheItemStale,
        0x8010_0072 => R::CacheItemTooBig,
        _ => R::UnknownError,
    }
}

/// Map a `pcsc` error to the MS-RDPESC return code.
pub fn map_pcsc_error(e: pcsc::Error) -> ReturnCode {
    // `pcsc::Error` is `repr(u32)` with the raw SCARD_* values as discriminants.
    #[allow(clippy::as_conversions)]
    return_code_from_u32(e as u32)
}

/// Map pcsc-lite reader state bits (plus the event counter) to the wire flags.
pub fn state_to_wire(s: pcsc::State, event_count: u32) -> u32 {
    let table = [
        (pcsc::State::IGNORE, state::IGNORE),
        (pcsc::State::CHANGED, state::CHANGED),
        (pcsc::State::UNKNOWN, state::UNKNOWN),
        (pcsc::State::UNAVAILABLE, state::UNAVAILABLE),
        (pcsc::State::EMPTY, state::EMPTY),
        (pcsc::State::PRESENT, state::PRESENT),
        (pcsc::State::ATRMATCH, state::ATRMATCH),
        (pcsc::State::EXCLUSIVE, state::EXCLUSIVE),
        (pcsc::State::INUSE, state::INUSE),
        (pcsc::State::MUTE, state::MUTE),
        (pcsc::State::UNPOWERED, state::UNPOWERED),
    ];
    let mut out = (event_count & 0xFFFF) << 16;
    for (p, w) in table {
        if s.contains(p) {
            out |= w;
        }
    }
    out
}

/// Map wire reader state flags (plus the counter) to pcsc-lite's `State`.
pub fn state_from_wire(w: u32) -> pcsc::State {
    let table = [
        (state::IGNORE, pcsc::State::IGNORE),
        (state::CHANGED, pcsc::State::CHANGED),
        (state::UNKNOWN, pcsc::State::UNKNOWN),
        (state::UNAVAILABLE, pcsc::State::UNAVAILABLE),
        (state::EMPTY, pcsc::State::EMPTY),
        (state::PRESENT, pcsc::State::PRESENT),
        (state::ATRMATCH, pcsc::State::ATRMATCH),
        (state::EXCLUSIVE, pcsc::State::EXCLUSIVE),
        (state::INUSE, pcsc::State::INUSE),
        (state::MUTE, pcsc::State::MUTE),
        (state::UNPOWERED, pcsc::State::UNPOWERED),
    ];
    let mut s = pcsc::State::UNAWARE;
    for (wf, p) in table {
        if w & wf != 0 {
            s |= p;
        }
    }
    // Keep the event counter: pcsc-lite compares it to detect card swaps.
    pcsc::State::from_bits_retain(s.bits() | DWORD::from(w & 0xFFFF_0000))
}

/// Map pcsc-lite `SCardStatus` bits to the MS-RDPESC card state enum.
pub fn card_state_from_status(s: pcsc::Status) -> CardState {
    if s.contains(pcsc::Status::SPECIFIC) {
        CardState::SpecificMode
    } else if s.contains(pcsc::Status::NEGOTIABLE) {
        CardState::Negotiable
    } else if s.contains(pcsc::Status::POWERED) {
        CardState::Powered
    } else if s.contains(pcsc::Status::SWALLOWED) {
        CardState::Swallowed
    } else if s.contains(pcsc::Status::PRESENT) {
        CardState::Present
    } else if s.contains(pcsc::Status::ABSENT) {
        CardState::Absent
    } else {
        CardState::Unknown
    }
}

fn protocol_from_pcsc(p: Option<pcsc::Protocol>) -> Option<Protocol> {
    p.map(|p| match p {
        pcsc::Protocol::T0 => Protocol::T0,
        pcsc::Protocol::T1 => Protocol::T1,
        pcsc::Protocol::RAW => Protocol::Raw,
    })
}

fn protocols_to_pcsc(m: ProtocolMask) -> Protocols {
    let mut p = Protocols::UNDEFINED;
    if m.t0 {
        p |= Protocols::T0;
    }
    if m.t1 {
        p |= Protocols::T1;
    }
    if m.raw {
        p |= Protocols::RAW;
    }
    p
}

fn share_to_pcsc(s: ShareMode) -> PShare {
    match s {
        ShareMode::Exclusive => PShare::Exclusive,
        ShareMode::Shared => PShare::Shared,
        ShareMode::Direct => PShare::Direct,
    }
}

fn disp_to_pcsc(d: Disposition) -> PDisp {
    match d {
        Disposition::Leave => PDisp::LeaveCard,
        Disposition::Reset => PDisp::ResetCard,
        Disposition::Unpower => PDisp::UnpowerCard,
        Disposition::Eject => PDisp::EjectCard,
    }
}

fn scope_to_pcsc(s: Scope) -> pcsc::Scope {
    match s {
        Scope::User => pcsc::Scope::User,
        Scope::Terminal => pcsc::Scope::Terminal,
        Scope::System => pcsc::Scope::System,
    }
}

/// Translate a Windows `SCardControl` code into the pcsc-lite one. Codes that already
/// look like pcsc-lite codes (`0x42......`) pass through.
// DWORD is c_ulong: u64 on Linux (the try_from narrows), u32 on Windows (a no-op there).
#[allow(clippy::useless_conversion)]
pub fn translate_control_code(code: u32) -> u32 {
    const FILE_DEVICE_SMARTCARD: u32 = 0x31;
    if code >> 16 == FILE_DEVICE_SMARTCARD {
        u32::try_from(pcsc::ctl_code(DWORD::from((code >> 2) & 0xFFF))).unwrap_or(code)
    } else {
        code
    }
}

/// Every attribute pcsc can name; ids outside it are rejected.
const ATTRIBUTES: &[Attribute] = &[
    Attribute::VendorName,
    Attribute::VendorIfdType,
    Attribute::VendorIfdVersion,
    Attribute::VendorIfdSerialNo,
    Attribute::ChannelId,
    Attribute::AsyncProtocolTypes,
    Attribute::DefaultClk,
    Attribute::MaxClk,
    Attribute::DefaultDataRate,
    Attribute::MaxDataRate,
    Attribute::MaxIfsd,
    Attribute::SyncProtocolTypes,
    Attribute::PowerMgmtSupport,
    Attribute::UserToCardAuthDevice,
    Attribute::UserAuthInputDevice,
    Attribute::Characteristics,
    Attribute::CurrentProtocolType,
    Attribute::CurrentClk,
    Attribute::CurrentF,
    Attribute::CurrentD,
    Attribute::CurrentN,
    Attribute::CurrentW,
    Attribute::CurrentIfsc,
    Attribute::CurrentIfsd,
    Attribute::CurrentBwt,
    Attribute::CurrentCwt,
    Attribute::CurrentEbcEncoding,
    Attribute::ExtendedBwt,
    Attribute::IccPresence,
    Attribute::IccInterfaceStatus,
    Attribute::CurrentIoState,
    Attribute::AtrString,
    Attribute::IccTypePerAtr,
    Attribute::EscReset,
    Attribute::EscCancel,
    Attribute::EscAuthrequest,
    Attribute::Maxinput,
    Attribute::SupressT1IfsRequest,
];

/// What a server attribute id resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attr {
    /// A pcsc attribute passed through.
    Native(Attribute),
    /// `SCARD_ATTR_DEVICE_FRIENDLY_NAME` / `_SYSTEM_NAME` (`_A` or `_W`): answered with the
    /// reader name. The `pcsc-sys` constants of these four system-class attributes lack the
    /// `0x7FFF` class (`0x0003` instead of `0x7FFF0003`), so they cannot be forwarded.
    ReaderName {
        /// UTF-16 (`_W`) instead of ANSI.
        wide: bool,
    },
}

fn attribute_from_id(id: u32) -> Option<Attr> {
    match id {
        0x7FFF_0003 | 0x7FFF_0004 => return Some(Attr::ReaderName { wide: false }),
        0x7FFF_0005 | 0x7FFF_0006 => return Some(Attr::ReaderName { wide: true }),
        _ => {}
    }
    ATTRIBUTES
        .iter()
        .copied()
        .find(|a| {
            #[allow(clippy::as_conversions)]
            let v = *a as u32;
            v == id
        })
        .map(Attr::Native)
}

/// NUL-terminated ANSI text to NUL-terminated UTF-16LE bytes.
pub fn ansi_to_wide(data: &[u8]) -> Vec<u8> {
    let end = data.iter().position(|b| *b == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end])
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct CtxSlot {
    ctx: Context,
    /// Context for short administrative calls (reader list, liveness) that is never used
    /// for anything long, so they cannot queue behind pcsc-lite's per-context lock.
    admin: Context,
    scope: pcsc::Scope,
    /// Waiter contexts of in-flight `get_status_change` calls: (waiter id, context).
    waiters: Mutex<Vec<(u64, Context)>>,
}

/// One connected card plus its (possibly open) transaction.
struct CardInner {
    // Declared first so it drops (ends the transaction) before `card`.
    tx: Option<Transaction<'static>>,
    card: Option<Card>,
    protocol: Option<Protocol>,
}

impl CardInner {
    fn with_card<R>(&self, f: impl FnOnce(&Card) -> R) -> PcscResult<R> {
        match (&self.tx, &self.card) {
            (Some(tx), _) => Ok(f(tx)),
            (None, Some(c)) => Ok(f(c)),
            (None, None) => Err(ReturnCode::InvalidHandle),
        }
    }
}

/// [`PcscApi`] backed by libpcsclite.
#[derive(Default)]
pub struct RealPcsc {
    next: AtomicU64,
    ctxs: Mutex<HashMap<CtxId, Arc<CtxSlot>>>,
    cards: Mutex<HashMap<CardId, Arc<Mutex<CardInner>>>>,
    pnp: PnpCounter,
}

impl std::fmt::Debug for RealPcsc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealPcsc")
            .field("contexts", &lock(&self.ctxs).len())
            .field("cards", &lock(&self.cards).len())
            .finish()
    }
}

impl RealPcsc {
    /// A backend with no contexts yet (no connection to `pcscd` is made until
    /// `establish`).
    pub fn new() -> Self {
        Self::default()
    }

    fn mint(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn ctx(&self, id: CtxId) -> PcscResult<Arc<CtxSlot>> {
        lock(&self.ctxs)
            .get(&id)
            .cloned()
            .ok_or(ReturnCode::InvalidHandle)
    }

    fn card(&self, id: CardId) -> PcscResult<Arc<Mutex<CardInner>>> {
        lock(&self.cards)
            .get(&id)
            .cloned()
            .ok_or(ReturnCode::InvalidHandle)
    }
}

fn to_cstring(s: &str) -> PcscResult<CString> {
    CString::new(s).map_err(|_| ReturnCode::InvalidParameter)
}

fn active_protocol(card: &Card) -> Option<Protocol> {
    card.status2_owned()
        .ok()
        .and_then(|s| protocol_from_pcsc(s.protocol2()))
}

impl PcscApi for RealPcsc {
    fn establish(&self, scope: Scope) -> PcscResult<CtxId> {
        let sc = scope_to_pcsc(scope);
        let ctx = Context::establish(sc).map_err(map_pcsc_error)?;
        let admin = Context::establish(sc).map_err(map_pcsc_error)?;
        let id = self.mint();
        lock(&self.ctxs).insert(
            id,
            Arc::new(CtxSlot {
                ctx,
                admin,
                scope: sc,
                waiters: Mutex::new(Vec::new()),
            }),
        );
        Ok(id)
    }

    fn release(&self, ctx: CtxId) -> PcscResult<()> {
        let slot = lock(&self.ctxs)
            .remove(&ctx)
            .ok_or(ReturnCode::InvalidHandle)?;
        for (_, w) in lock(&slot.waiters).iter() {
            let _ = w.cancel();
        }
        // Cards keep their own `Context` clone; the context itself is released when the
        // last clone goes away.
        Ok(())
    }

    fn is_valid(&self, ctx: CtxId) -> PcscResult<()> {
        // A real round trip: the local handle check alone would not notice a dead daemon.
        // The server then sees NoService / ServiceStopped and establishes a new context.
        let slot = self.ctx(ctx)?;
        slot.admin.is_valid().map_err(map_pcsc_error)?;
        slot.admin
            .list_readers_owned()
            .map(|_| ())
            .map_err(map_pcsc_error)
    }

    fn list_readers(&self, ctx: CtxId) -> PcscResult<Vec<String>> {
        let slot = self.ctx(ctx)?;
        let names = slot.admin.list_readers_owned().map_err(map_pcsc_error)?;
        if names.is_empty() {
            return Err(ReturnCode::NoReadersAvailable);
        }
        Ok(names
            .into_iter()
            .map(|n| n.to_string_lossy().into_owned())
            .collect())
    }

    fn get_status_change(
        &self,
        ctx: CtxId,
        timeout: Option<Duration>,
        query: &[ReaderQuery],
        cancel: &AtomicBool,
    ) -> PcscResult<Vec<ReaderUpdate>> {
        let slot = self.ctx(ctx)?;
        let waiter = Context::establish(slot.scope).map_err(map_pcsc_error)?;
        let wid = self.mint();
        lock(&slot.waiters).push((wid, waiter.clone()));
        // Removes the waiter on every exit, unwinding included.
        struct WaiterGuard<'a>(&'a CtxSlot, u64);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                lock(&self.0.waiters).retain(|(id, _)| *id != self.1);
            }
        }
        let _guard = WaiterGuard(&slot, wid);
        status_change(&slot.admin, &self.pnp, &waiter, timeout, query, cancel)
    }

    fn cancel(&self, ctx: CtxId) -> PcscResult<()> {
        let slot = self.ctx(ctx)?;
        for (_, w) in lock(&slot.waiters).iter() {
            let _ = w.cancel();
        }
        Ok(())
    }

    fn connect(
        &self,
        ctx: CtxId,
        reader: &str,
        share: ShareMode,
        protocols: ProtocolMask,
    ) -> PcscResult<Connected> {
        let slot = self.ctx(ctx)?;
        let name = to_cstring(reader)?;
        let card = slot
            .ctx
            .connect(&name, share_to_pcsc(share), protocols_to_pcsc(protocols))
            .map_err(map_pcsc_error)?;
        let protocol = if share == ShareMode::Direct {
            None
        } else {
            active_protocol(&card)
        };
        let id = self.mint();
        lock(&self.cards).insert(
            id,
            Arc::new(Mutex::new(CardInner {
                tx: None,
                card: Some(card),
                protocol,
            })),
        );
        Ok(Connected { card: id, protocol })
    }

    fn reconnect(
        &self,
        card: CardId,
        share: ShareMode,
        protocols: ProtocolMask,
        init: Disposition,
    ) -> PcscResult<Option<Protocol>> {
        let slot = self.card(card)?;
        let mut g = lock(&slot);
        let (sh, pr, di) = (
            share_to_pcsc(share),
            protocols_to_pcsc(protocols),
            disp_to_pcsc(init),
        );
        let inner = &mut *g;
        match (&mut inner.tx, &mut inner.card) {
            (Some(tx), _) => tx.reconnect(sh, pr, di).map_err(map_pcsc_error)?,
            (None, Some(c)) => c.reconnect(sh, pr, di).map_err(map_pcsc_error)?,
            (None, None) => return Err(ReturnCode::InvalidHandle),
        }
        let proto = if share == ShareMode::Direct {
            None
        } else {
            inner.with_card(active_protocol)?
        };
        inner.protocol = proto;
        Ok(proto)
    }

    fn disconnect(&self, card: CardId, disposition: Disposition) -> PcscResult<()> {
        let slot = lock(&self.cards)
            .remove(&card)
            .ok_or(ReturnCode::InvalidHandle)?;
        let mut g = lock(&slot);
        // End any open transaction first (the guard borrows the card).
        drop(g.tx.take());
        match g.card.take() {
            Some(c) => c.disconnect(disp_to_pcsc(disposition)).map_err(|(c, e)| {
                // Dropping resets the card, which also frees the handle.
                drop(c);
                map_pcsc_error(e)
            }),
            None => Err(ReturnCode::InvalidHandle),
        }
    }

    fn begin_transaction(&self, card: CardId) -> PcscResult<()> {
        let slot = self.card(card)?;
        let mut g = lock(&slot);
        if g.tx.is_some() {
            return Err(ReturnCode::SharingViolation);
        }
        let c = g.card.as_mut().ok_or(ReturnCode::InvalidHandle)?;
        // SAFETY: the `Card` lives in this heap slot (an `Arc<Mutex<CardInner>>`) and is
        // never moved while `tx` is `Some`: `card` is only touched through `tx` meanwhile,
        // `disconnect` takes `tx` before `card`, and the field order drops `tx` first.
        // The extended lifetime therefore never outlives the borrowed card.
        let card_ref: &'static mut Card = unsafe { &mut *std::ptr::from_mut(c) };
        let tx = card_ref.transaction().map_err(map_pcsc_error)?;
        g.tx = Some(tx);
        Ok(())
    }

    fn end_transaction(&self, card: CardId, disposition: Disposition) -> PcscResult<()> {
        let slot = self.card(card)?;
        let mut g = lock(&slot);
        let Some(tx) = g.tx.take() else {
            return Err(ReturnCode::NotTransacted);
        };
        match tx.end(disp_to_pcsc(disposition)) {
            Ok(()) => Ok(()),
            Err((tx, e)) => {
                g.tx = Some(tx);
                Err(map_pcsc_error(e))
            }
        }
    }

    fn status(&self, card: CardId) -> PcscResult<CardStatusInfo> {
        let slot = self.card(card)?;
        let g = lock(&slot);
        let st = g
            .with_card(|c| c.status2_owned())?
            .map_err(map_pcsc_error)?;
        let reader = st
            .reader_names()
            .first()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(CardStatusInfo {
            reader,
            state: card_state_from_status(st.status()),
            protocol: protocol_from_pcsc(st.protocol2()),
            atr: st.atr().to_vec(),
        })
    }

    fn transmit(&self, card: CardId, send: &[u8], recv_cap: usize) -> Result<Vec<u8>, SizedError> {
        let slot = self.card(card).map_err(|c| (c, 0))?;
        let g = lock(&slot);
        // `Card::transmit` panics on direct connections; refuse them here.
        if g.protocol.is_none() {
            return Err((ReturnCode::ProtoMismatch, 0));
        }
        let mut buf = vec![0u8; recv_cap.clamp(2, MAX_RECV)];
        let r = g
            .with_card(|c| c.transmit2(send, &mut buf).map(<[u8]>::to_vec))
            .map_err(|c| (c, 0))?;
        r.map_err(|(e, need)| (map_pcsc_error(e), need))
    }

    fn control(
        &self,
        card: CardId,
        code: u32,
        input: &[u8],
        recv_cap: usize,
    ) -> Result<Vec<u8>, SizedError> {
        let slot = self.card(card).map_err(|c| (c, 0))?;
        let g = lock(&slot);
        let mut buf = vec![0u8; recv_cap.min(MAX_RECV)];
        let code = translate_control_code(code);
        let r = g
            .with_card(|c| {
                c.control(DWORD::from(code), input, &mut buf)
                    .map(<[u8]>::to_vec)
            })
            .map_err(|c| (c, 0))?;
        r.map_err(|e| (map_pcsc_error(e), 0))
    }

    fn get_attrib(&self, card: CardId, attr: u32) -> PcscResult<Vec<u8>> {
        let kind = attribute_from_id(attr).ok_or(ReturnCode::UnsupportedFeature)?;
        let slot = self.card(card)?;
        let g = lock(&slot);
        match kind {
            Attr::Native(a) => g
                .with_card(|c| c.get_attribute_owned(a))?
                .map_err(map_pcsc_error),
            Attr::ReaderName { wide } => {
                let st = g
                    .with_card(|c| c.status2_owned())?
                    .map_err(map_pcsc_error)?;
                let name = st.reader_names().first().ok_or(ReturnCode::UnknownReader)?;
                let mut bytes = name.as_bytes_with_nul().to_vec();
                if wide {
                    bytes = ansi_to_wide(&bytes);
                }
                Ok(bytes)
            }
        }
    }

    fn set_attrib(&self, card: CardId, attr: u32, data: &[u8]) -> PcscResult<()> {
        let Some(Attr::Native(a)) = attribute_from_id(attr) else {
            return Err(ReturnCode::UnsupportedFeature);
        };
        let slot = self.card(card)?;
        let g = lock(&slot);
        g.with_card(|c| c.set_attribute(a, data))?
            .map_err(map_pcsc_error)
    }
}

/// Per-backend PnP event counter (high word of the `\\?PnP?\Notification` state).
///
/// pcsc-lite has no such counter (its PnP wait ignores the state passed in and parks until the
/// next hot-plug event), so the Windows contract is emulated: the counter is monotonic, in
/// `1..=0xFFFF` (never `UNAWARE`), and is bumped whenever the observed reader set differs from
/// the last observed one or a PnP wake-up fires.
#[derive(Debug)]
pub struct PnpCounter {
    inner: Mutex<(Option<Vec<String>>, u32)>,
}

impl Default for PnpCounter {
    fn default() -> Self {
        Self {
            inner: Mutex::new((None, 1)),
        }
    }
}

impl PnpCounter {
    fn next(c: u32) -> u32 {
        if c >= 0xFFFF { 1 } else { c + 1 }
    }

    /// Record the current reader set; returns the counter.
    pub fn observe(&self, names: &[String]) -> u32 {
        let mut sorted = names.to_vec();
        sorted.sort_unstable();
        let mut g = lock(&self.inner);
        match &g.0 {
            Some(last) if *last == sorted => {}
            Some(_) => {
                g.1 = Self::next(g.1);
                g.0 = Some(sorted);
            }
            None => g.0 = Some(sorted),
        }
        g.1
    }

    /// A hot-plug wake-up fired.
    pub fn bump(&self) -> u32 {
        let mut g = lock(&self.inner);
        g.1 = Self::next(g.1);
        g.1
    }

    /// The counter without observing anything.
    pub fn current(&self) -> u32 {
        lock(&self.inner).1
    }
}

fn current_signature(admin: &Context, pnp: &PnpCounter) -> u32 {
    match admin.list_readers_owned() {
        Ok(v) => {
            let names: Vec<String> = v
                .into_iter()
                .map(|n| n.to_string_lossy().into_owned())
                .collect();
            pnp.observe(&names)
        }
        // Daemon trouble: report no change rather than inventing one.
        Err(_) => pnp.current(),
    }
}

/// The blocking part of `get_status_change`, on the waiter context.
///
/// Real readers go to pcsc-lite. `PNP_READER` entries are answered from
/// [`PnpCounter`]: at once when the caller's counter is stale (a first poll with `UNAWARE`
/// included, like Windows), otherwise the pcsc-lite PnP wait is used to sleep until the next
/// hot-plug event, which bumps the counter. `admin` is only used for the reader list.
fn status_change(
    admin: &Context,
    pnp: &PnpCounter,
    waiter: &Context,
    timeout: Option<Duration>,
    query: &[ReaderQuery],
    cancel: &AtomicBool,
) -> PcscResult<Vec<ReaderUpdate>> {
    let is_pnp = |q: &ReaderQuery| q.name == PNP_READER;
    let has_pnp = query.iter().any(is_pnp);
    let mut states = Vec::with_capacity(query.len());
    for q in query {
        states.push(pcsc::ReaderState::new(
            to_cstring(&q.name)?,
            state_from_wire(q.current_state),
        ));
    }
    // Assemble the answer: PnP entries from the signature, others from pcsc.
    let build = |states: &[pcsc::ReaderState], sig: u32| -> Vec<ReaderUpdate> {
        query
            .iter()
            .zip(states)
            .map(|(q, s)| {
                if is_pnp(q) {
                    let changed = if q.current_state >> 16 != sig {
                        state::CHANGED
                    } else {
                        0
                    };
                    return ReaderUpdate {
                        name: q.name.clone(),
                        event_state: (sig << 16) | changed,
                        atr: Vec::new(),
                    };
                }
                let mut ev = state_to_wire(s.event_state(), s.event_count());
                if ev == 0 && q.current_state != 0 {
                    // pcsc-lite left the entry untouched: nothing changed.
                    ev = q.current_state & !state::CHANGED;
                }
                ReaderUpdate {
                    name: q.name.clone(),
                    event_state: ev,
                    atr: s.atr().to_vec(),
                }
            })
            .collect()
    };
    let pnp_stale = |sig: u32| {
        query
            .iter()
            .any(|q| is_pnp(q) && q.current_state >> 16 != sig)
    };
    let others_changed = |states: &[pcsc::ReaderState]| {
        query
            .iter()
            .zip(states)
            .any(|(q, s)| !is_pnp(q) && s.event_state().contains(pcsc::State::CHANGED))
    };
    let deadline = timeout.map(|t| Instant::now() + t);
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(ReturnCode::Cancelled);
        }
        let sig = if has_pnp {
            current_signature(admin, pnp)
        } else {
            0
        };
        if has_pnp && pnp_stale(sig) {
            // Answer now; sample the real readers without waiting.
            match waiter.get_status_change(Duration::ZERO, &mut states) {
                Ok(()) | Err(pcsc::Error::Timeout) => {}
                Err(e) => return Err(map_pcsc_error(e)),
            }
            return Ok(build(&states, sig));
        }
        let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let slice = remaining.map_or(SLICE, |r| r.min(SLICE));
        match waiter.get_status_change(slice, &mut states) {
            Ok(()) => {
                let other = others_changed(&states);
                if !has_pnp {
                    // pcsc-lite reports the change itself.
                    return Ok(build(&states, 0));
                }
                if !other {
                    // The PnP wait fired: a hot-plug event, even if the names are the same.
                    pnp.bump();
                }
                let sig = current_signature(admin, pnp);
                if other || pnp_stale(sig) {
                    return Ok(build(&states, sig));
                }
                // Nothing to report: do not spin if pcsc-lite keeps returning at once.
                if remaining.is_some_and(|r| r.is_zero()) {
                    return Err(ReturnCode::Timeout);
                }
                std::thread::sleep(remaining.map_or(SPIN_GUARD, |r| r.min(SPIN_GUARD)));
            }
            Err(pcsc::Error::Timeout) => {
                if remaining.is_some_and(|r| r <= SLICE) {
                    return Err(ReturnCode::Timeout);
                }
            }
            Err(e) => return Err(map_pcsc_error(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_flags_round_trip_and_match_pcsc_bits() {
        let all = [
            (state::IGNORE, pcsc::State::IGNORE),
            (state::CHANGED, pcsc::State::CHANGED),
            (state::UNKNOWN, pcsc::State::UNKNOWN),
            (state::UNAVAILABLE, pcsc::State::UNAVAILABLE),
            (state::EMPTY, pcsc::State::EMPTY),
            (state::PRESENT, pcsc::State::PRESENT),
            (state::ATRMATCH, pcsc::State::ATRMATCH),
            (state::EXCLUSIVE, pcsc::State::EXCLUSIVE),
            (state::INUSE, pcsc::State::INUSE),
            (state::MUTE, pcsc::State::MUTE),
            (state::UNPOWERED, pcsc::State::UNPOWERED),
        ];
        for (w, p) in all {
            assert_eq!(
                DWORD::from(w),
                p.bits(),
                "wire flag equals the pcsc-lite flag"
            );
            assert_eq!(state_to_wire(p, 0), w);
            assert_eq!(state_from_wire(w), p);
        }
        // The event counter rides in the high word both ways.
        let s = state_from_wire(0x0003_0000 | state::PRESENT);
        assert_eq!(
            s.bits(),
            DWORD::from(0x0003_0000u32) | pcsc::State::PRESENT.bits()
        );
        assert_eq!(
            state_to_wire(pcsc::State::PRESENT | pcsc::State::CHANGED, 3),
            0x0003_0000 | state::PRESENT | state::CHANGED
        );
    }

    #[test]
    fn every_pcsc_error_keeps_its_numeric_value() {
        use pcsc::Error as E;
        let errs = [
            E::InternalError,
            E::Cancelled,
            E::InvalidHandle,
            E::InvalidParameter,
            E::InvalidTarget,
            E::NoMemory,
            E::WaitedTooLong,
            E::InsufficientBuffer,
            E::UnknownReader,
            E::Timeout,
            E::SharingViolation,
            E::NoSmartcard,
            E::UnknownCard,
            E::CantDispose,
            E::ProtoMismatch,
            E::NotReady,
            E::InvalidValue,
            E::SystemCancelled,
            E::CommError,
            E::InvalidAtr,
            E::NotTransacted,
            E::ReaderUnavailable,
            E::Shutdown,
            E::PciTooSmall,
            E::ReaderUnsupported,
            E::DuplicateReader,
            E::CardUnsupported,
            E::NoService,
            E::ServiceStopped,
            E::IccInstallation,
            E::IccCreateorder,
            E::UnsupportedFeature,
            E::DirNotFound,
            E::FileNotFound,
            E::NoDir,
            E::NoFile,
            E::NoAccess,
            E::WriteTooMany,
            E::BadSeek,
            E::InvalidChv,
            E::UnknownResMng,
            E::NoSuchCertificate,
            E::CertificateUnavailable,
            E::NoReadersAvailable,
            E::CommDataLost,
            E::NoKeyContainer,
            E::ServerTooBusy,
            E::UnsupportedCard,
            E::UnresponsiveCard,
            E::UnpoweredCard,
            E::ResetCard,
            E::RemovedCard,
            E::SecurityViolation,
            E::WrongChv,
            E::ChvBlocked,
            E::Eof,
            E::CancelledByUser,
            E::CardNotAuthenticated,
            E::CacheItemNotFound,
            E::CacheItemStale,
            E::CacheItemTooBig,
        ];
        for e in errs {
            #[allow(clippy::as_conversions)]
            let raw = e as u32;
            let rc = map_pcsc_error(e);
            assert_ne!(rc, ReturnCode::UnknownError, "{e:?} must be mapped");
            assert_eq!(u32::from(rc), raw, "{e:?}");
        }
        assert_eq!(
            map_pcsc_error(pcsc::Error::NoService),
            ReturnCode::NoService
        );
        assert_eq!(
            map_pcsc_error(pcsc::Error::NoReadersAvailable),
            ReturnCode::NoReadersAvailable
        );
        assert_eq!(return_code_from_u32(0x8010_FFFF), ReturnCode::UnknownError);
    }

    #[test]
    #[allow(clippy::useless_conversion)] // DWORD is u32 on Windows, u64 on Linux
    fn control_codes_are_translated() {
        // CM_IOCTL_GET_FEATURE_REQUEST as sent by Windows: CTL_CODE(0x31, 3400, BUFFERED, ANY).
        assert_eq!(
            translate_control_code(0x0031_3520),
            u32::try_from(pcsc::ctl_code(3400)).unwrap_or(0)
        );
        assert_eq!(
            translate_control_code(0x0031_0004),
            u32::try_from(pcsc::ctl_code(1)).unwrap_or(0)
        );
        // A code that is not a smart card one is left alone.
        assert_eq!(translate_control_code(0x4200_0D48), 0x4200_0D48);
    }

    #[test]
    fn protocol_and_attribute_tables() {
        assert_eq!(
            ProtocolMask::from_wire(0x8000_0000),
            ProtocolMask {
                t0: true,
                t1: true,
                raw: false
            }
        );
        assert_eq!(
            protocols_to_pcsc(ProtocolMask::from_wire(3)),
            Protocols::T0 | Protocols::T1
        );
        assert!(attribute_from_id(0x0009_0303).is_some()); // SCARD_ATTR_ATR_STRING
        assert!(attribute_from_id(0xDEAD_BEEF).is_none());
        assert_eq!(
            card_state_from_status(pcsc::Status::ABSENT),
            CardState::Absent
        );
        assert_eq!(
            card_state_from_status(
                pcsc::Status::PRESENT | pcsc::Status::POWERED | pcsc::Status::NEGOTIABLE
            ),
            CardState::Negotiable
        );
    }

    #[test]
    fn pnp_counter_is_monotonic_and_never_unaware() {
        let pnp = PnpCounter::default();
        let a = vec!["Reader A".to_owned(), "Reader B".to_owned()];
        let b = vec!["Reader B".to_owned(), "Reader A".to_owned()];
        let c = vec!["Reader A".to_owned()];
        let first = pnp.observe(&a);
        assert_eq!(
            pnp.observe(&b),
            first,
            "same set in another order: unchanged"
        );
        let second = pnp.observe(&c);
        assert_eq!(second, first + 1, "a different set bumps");
        assert_eq!(pnp.bump(), second + 1, "a wake-up bumps");
        assert_eq!(
            pnp.observe(&c),
            second + 1,
            "observing the same set does not"
        );
        let mut x = PnpCounter::next(0xFFFF);
        assert_eq!(x, 1, "wraps past UNAWARE");
        x = PnpCounter::next(x);
        assert_eq!(x, 2);
    }

    #[test]
    fn wide_attribute_ids_and_text() {
        let w = Some(Attr::ReaderName { wide: true });
        assert_eq!(attribute_from_id(0x7FFF_0005), w);
        assert_eq!(attribute_from_id(0x7FFF_0006), w);
        assert_eq!(
            attribute_from_id(0x7FFF_0003),
            Some(Attr::ReaderName { wide: false })
        );
        assert_eq!(
            attribute_from_id(0x0003),
            None,
            "the broken pcsc-sys value is not accepted"
        );
        assert_eq!(ansi_to_wide(b"ab\0junk"), vec![b'a', 0, b'b', 0, 0, 0]);
    }
}
