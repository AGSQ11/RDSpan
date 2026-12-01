//! The PC/SC abstraction the smart card backend runs on.
//!
//! [`PcscApi`] is deliberately small and object safe: contexts and cards are opaque `u64`
//! ids minted by the implementation, so the backend never touches `pcsc` types and tests
//! can swap in [`super::fake::FakePcsc`]. Every method returns an MS-RDPESC
//! [`ReturnCode`] on failure; mapping from the native error space is the implementation's
//! job (see [`super::real::map_pcsc_error`]).
//!
//! Flag values (reader states, protocols, share modes, dispositions) cross this boundary in
//! their **wire** (Windows) encoding, except protocols which are modelled as [`Protocol`].

use std::fmt;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ironrdp_rdpdr::pdu::esc::{CardState, ReturnCode, Scope};

/// Opaque context id (becomes the `SCARDCONTEXT` the server sees).
pub type CtxId = u64;
/// Opaque card id (becomes the `SCARDHANDLE` the server sees).
pub type CardId = u64;
/// Result of a PC/SC operation.
pub type PcscResult<T> = Result<T, ReturnCode>;

/// Largest APDU / control response PC/SC accepts (`MAX_BUFFER_SIZE_EXTENDED`).
pub const MAX_RECV: usize = 65_548;
/// Name of the pseudo reader that reports reader arrival and removal.
pub const PNP_READER: &str = "\\\\?PnP?\\Notification";

/// Reader state flags (`SCARD_STATE_*`), identical in MS-RDPESC and pcsc-lite.
pub mod state {
    /// No state known (always returns immediately).
    pub const UNAWARE: u32 = 0x0000;
    /// Ignore this reader.
    pub const IGNORE: u32 = 0x0001;
    /// State changed since the caller's `current_state`.
    pub const CHANGED: u32 = 0x0002;
    /// Reader unknown.
    pub const UNKNOWN: u32 = 0x0004;
    /// Reader unavailable.
    pub const UNAVAILABLE: u32 = 0x0008;
    /// No card in the reader.
    pub const EMPTY: u32 = 0x0010;
    /// Card present.
    pub const PRESENT: u32 = 0x0020;
    /// ATR matched a `LocateCards` mask.
    pub const ATRMATCH: u32 = 0x0040;
    /// Card in exclusive use.
    pub const EXCLUSIVE: u32 = 0x0080;
    /// Card in shared use.
    pub const INUSE: u32 = 0x0100;
    /// Card mute.
    pub const MUTE: u32 = 0x0200;
    /// Card unpowered.
    pub const UNPOWERED: u32 = 0x0400;
    /// Mask of the flag bits; the upper 16 bits carry the event counter.
    pub const FLAGS_MASK: u32 = 0xFFFF;
}

/// One entry of a `GetStatusChange` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderQuery {
    /// Reader name, or [`PNP_READER`].
    pub name: String,
    /// The state the caller already knows (flags plus the event counter in the high word).
    pub current_state: u32,
}

/// One entry of a `GetStatusChange` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderUpdate {
    /// Reader name as queried.
    pub name: String,
    /// New state (flags plus the event counter in the high word).
    pub event_state: u32,
    /// ATR of the inserted card (empty without card).
    pub atr: Vec<u8>,
}

/// Active protocol of a connection (`None` for direct connections).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// ISO 7816 T=0.
    T0,
    /// ISO 7816 T=1.
    T1,
    /// Raw transport.
    Raw,
}

impl Protocol {
    /// MS-RDPESC `SCARD_PROTOCOL_*` value.
    pub fn to_wire(self) -> u32 {
        match self {
            Self::T0 => 0x1,
            Self::T1 => 0x2,
            Self::Raw => 0x1_0000,
        }
    }
}

/// Set of acceptable protocols requested by `Connect` / `Reconnect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProtocolMask {
    /// T=0 acceptable.
    pub t0: bool,
    /// T=1 acceptable.
    pub t1: bool,
    /// Raw acceptable.
    pub raw: bool,
}

impl ProtocolMask {
    /// Decode the wire `dwPreferredProtocols`. `SCARD_PROTOCOL_DEFAULT` and the
    /// `SCARD_PROTOCOL_TX` combination both mean "T=0 or T=1".
    pub fn from_wire(bits: u32) -> Self {
        let default = bits & 0x8000_0000 != 0;
        Self {
            t0: default || bits & 0x1 != 0,
            t1: default || bits & 0x2 != 0,
            raw: bits & 0x1_0000 != 0,
        }
    }
}

/// `dwShareMode` of `Connect` / `Reconnect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareMode {
    /// `SCARD_SHARE_EXCLUSIVE`.
    Exclusive,
    /// `SCARD_SHARE_SHARED`.
    Shared,
    /// `SCARD_SHARE_DIRECT`.
    Direct,
}

impl ShareMode {
    /// Decode the wire value.
    pub fn from_wire(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::Exclusive),
            2 => Some(Self::Shared),
            3 => Some(Self::Direct),
            _ => None,
        }
    }
}

/// `dwDisposition` / `dwInitialization`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// `SCARD_LEAVE_CARD`.
    Leave,
    /// `SCARD_RESET_CARD`.
    Reset,
    /// `SCARD_UNPOWER_CARD`.
    Unpower,
    /// `SCARD_EJECT_CARD`.
    Eject,
}

impl Disposition {
    /// Decode the wire value.
    pub fn from_wire(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Leave),
            1 => Some(Self::Reset),
            2 => Some(Self::Unpower),
            3 => Some(Self::Eject),
            _ => None,
        }
    }
}

/// Result of `connect` / `reconnect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connected {
    /// New card id (unchanged by `reconnect`).
    pub card: CardId,
    /// Negotiated protocol.
    pub protocol: Option<Protocol>,
}

/// Result of `status`.
#[derive(Debug, Clone, PartialEq)]
pub struct CardStatusInfo {
    /// Reader the card is connected through.
    pub reader: String,
    /// MS-RDPESC card state.
    pub state: CardState,
    /// Active protocol.
    pub protocol: Option<Protocol>,
    /// ATR (at most 32 bytes are put on the wire).
    pub atr: Vec<u8>,
}

/// Failed transmit / control: the code and, for `InsufficientBuffer`, the size needed.
pub type SizedError = (ReturnCode, usize);

/// PC/SC as the smart card backend needs it. Implementations are shared between the
/// session task and worker threads, hence `Send + Sync`.
pub trait PcscApi: Send + Sync + fmt::Debug + 'static {
    /// `SCardEstablishContext`.
    fn establish(&self, scope: Scope) -> PcscResult<CtxId>;
    /// `SCardReleaseContext`. Cards still connected through it are dropped.
    fn release(&self, ctx: CtxId) -> PcscResult<()>;
    /// `SCardIsValidContext`.
    fn is_valid(&self, ctx: CtxId) -> PcscResult<()>;
    /// `SCardListReaders` (every reader). No readers is `NoReadersAvailable`.
    fn list_readers(&self, ctx: CtxId) -> PcscResult<Vec<String>>;
    /// `SCardGetStatusChange`: block until a reader differs from its `current_state`,
    /// `timeout` elapses (`Timeout`; `None` waits forever) or `cancel` is set / [`Self::cancel`]
    /// is called (`Cancelled`). Must never block other calls on the same context.
    fn get_status_change(
        &self,
        ctx: CtxId,
        timeout: Option<Duration>,
        query: &[ReaderQuery],
        cancel: &AtomicBool,
    ) -> PcscResult<Vec<ReaderUpdate>>;
    /// `SCardCancel`: wake every pending `get_status_change` of `ctx`.
    fn cancel(&self, ctx: CtxId) -> PcscResult<()>;
    /// `SCardConnect`.
    fn connect(
        &self,
        ctx: CtxId,
        reader: &str,
        share: ShareMode,
        protocols: ProtocolMask,
    ) -> PcscResult<Connected>;
    /// `SCardReconnect`.
    fn reconnect(
        &self,
        card: CardId,
        share: ShareMode,
        protocols: ProtocolMask,
        init: Disposition,
    ) -> PcscResult<Option<Protocol>>;
    /// `SCardDisconnect`.
    fn disconnect(&self, card: CardId, disposition: Disposition) -> PcscResult<()>;
    /// `SCardBeginTransaction`.
    fn begin_transaction(&self, card: CardId) -> PcscResult<()>;
    /// `SCardEndTransaction`.
    fn end_transaction(&self, card: CardId, disposition: Disposition) -> PcscResult<()>;
    /// `SCardStatus`.
    fn status(&self, card: CardId) -> PcscResult<CardStatusInfo>;
    /// `SCardTransmit`; `recv_cap` is the caller's buffer size.
    fn transmit(&self, card: CardId, send: &[u8], recv_cap: usize) -> Result<Vec<u8>, SizedError>;
    /// `SCardControl` with a Windows control code (translated by the implementation).
    fn control(
        &self,
        card: CardId,
        code: u32,
        input: &[u8],
        recv_cap: usize,
    ) -> Result<Vec<u8>, SizedError>;
    /// `SCardGetAttrib`.
    fn get_attrib(&self, card: CardId, attr: u32) -> PcscResult<Vec<u8>>;
    /// `SCardSetAttrib`.
    fn set_attrib(&self, card: CardId, attr: u32, data: &[u8]) -> PcscResult<()>;
}
