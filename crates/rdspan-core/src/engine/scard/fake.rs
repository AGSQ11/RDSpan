//! [`FakePcsc`]: an in-memory [`PcscApi`] with scriptable readers, cards and APDUs.
//!
//! It models just enough of pcsc-lite for the backend tests: reader and card hot-plug with
//! event counters, the `\\?PnP?\Notification` pseudo reader, blocking `get_status_change`
//! with timeout and cancel, connections, transactions, canned APDU / control responses and
//! one-shot error injection.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ironrdp_rdpdr::pdu::esc::{CardState, ReturnCode, Scope};

use super::api::{
    CardId, CardStatusInfo, Connected, CtxId, Disposition, PNP_READER, PcscApi, PcscResult,
    Protocol, ProtocolMask, ReaderQuery, ReaderUpdate, ShareMode, SizedError, state,
};

/// Polling period of a blocked `get_status_change` (it also wakes on every change).
const TICK: Duration = Duration::from_millis(20);

#[derive(Debug)]
struct FakeReader {
    name: String,
    atr: Option<Vec<u8>>,
    event_count: u32,
}

#[derive(Debug)]
struct FakeCard {
    ctx: CtxId,
    reader: String,
    protocol: Option<Protocol>,
    in_tx: bool,
}

#[derive(Debug, Default)]
struct FakeState {
    next: u64,
    readers: Vec<FakeReader>,
    pnp_count: u32,
    ctxs: HashSet<CtxId>,
    cards: HashMap<CardId, FakeCard>,
    apdus: HashMap<Vec<u8>, Vec<u8>>,
    controls: HashMap<u32, Vec<u8>>,
    log: Vec<Vec<u8>>,
    fail: HashMap<&'static str, ReturnCode>,
    cancels: HashMap<CtxId, u64>,
}

/// Scriptable in-memory PC/SC.
#[derive(Debug, Default)]
pub struct FakePcsc {
    inner: Mutex<FakeState>,
    cv: Condvar,
}

fn lock(m: &Mutex<FakeState>) -> MutexGuard<'_, FakeState> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeState {
    fn check(&mut self, op: &'static str) -> PcscResult<()> {
        match self.fail.remove(op) {
            Some(code) => Err(code),
            None => Ok(()),
        }
    }

    fn ctx_ok(&self, ctx: CtxId) -> PcscResult<()> {
        if self.ctxs.contains(&ctx) {
            Ok(())
        } else {
            Err(ReturnCode::InvalidHandle)
        }
    }

    fn reader_state(&self, name: &str) -> (u32, Vec<u8>) {
        if name == PNP_READER {
            return (self.pnp_count << 16, Vec::new());
        }
        match self.readers.iter().find(|r| r.name == name) {
            None => (state::UNKNOWN | state::IGNORE, Vec::new()),
            Some(r) => match &r.atr {
                Some(atr) => ((r.event_count << 16) | state::PRESENT, atr.clone()),
                None => ((r.event_count << 16) | state::EMPTY, Vec::new()),
            },
        }
    }
}

impl FakePcsc {
    /// An empty fake: no readers, no cards.
    pub fn new() -> Self {
        Self::default()
    }

    /// Plug a reader in (bumps the PnP counter).
    pub fn add_reader(&self, name: &str) {
        let mut g = lock(&self.inner);
        g.readers.push(FakeReader {
            name: name.to_owned(),
            atr: None,
            event_count: 0,
        });
        g.pnp_count += 1;
        self.cv.notify_all();
    }

    /// Unplug a reader (bumps the PnP counter).
    pub fn remove_reader(&self, name: &str) {
        let mut g = lock(&self.inner);
        g.readers.retain(|r| r.name != name);
        g.pnp_count += 1;
        self.cv.notify_all();
    }

    /// Insert a card with `atr` into `reader`.
    pub fn insert_card(&self, reader: &str, atr: &[u8]) {
        let mut g = lock(&self.inner);
        if let Some(r) = g.readers.iter_mut().find(|r| r.name == reader) {
            r.atr = Some(atr.to_vec());
            r.event_count += 1;
        }
        self.cv.notify_all();
    }

    /// Remove the card from `reader`.
    pub fn remove_card(&self, reader: &str) {
        let mut g = lock(&self.inner);
        if let Some(r) = g.readers.iter_mut().find(|r| r.name == reader) {
            r.atr = None;
            r.event_count += 1;
        }
        self.cv.notify_all();
    }

    /// Answer `command` with `response` (status word included).
    pub fn script_apdu(&self, command: &[u8], response: &[u8]) {
        lock(&self.inner)
            .apdus
            .insert(command.to_vec(), response.to_vec());
    }

    /// Answer `SCardControl(code)` (Windows code) with `response`.
    pub fn script_control(&self, code: u32, response: &[u8]) {
        lock(&self.inner).controls.insert(code, response.to_vec());
    }

    /// Make the next call of `op` (the trait method name) fail with `code`.
    pub fn fail_next(&self, op: &'static str, code: ReturnCode) {
        lock(&self.inner).fail.insert(op, code);
    }

    /// Every APDU transmitted so far.
    pub fn transmitted(&self) -> Vec<Vec<u8>> {
        lock(&self.inner).log.clone()
    }

    /// Number of live contexts.
    pub fn context_count(&self) -> usize {
        lock(&self.inner).ctxs.len()
    }

    /// Number of live card connections.
    pub fn card_count(&self) -> usize {
        lock(&self.inner).cards.len()
    }

    fn mint(g: &mut FakeState) -> u64 {
        g.next += 1;
        g.next
    }
}

impl PcscApi for FakePcsc {
    fn establish(&self, _scope: Scope) -> PcscResult<CtxId> {
        let mut g = lock(&self.inner);
        g.check("establish")?;
        let id = Self::mint(&mut g);
        g.ctxs.insert(id);
        Ok(id)
    }

    fn release(&self, ctx: CtxId) -> PcscResult<()> {
        let mut g = lock(&self.inner);
        g.check("release")?;
        g.ctx_ok(ctx)?;
        g.ctxs.remove(&ctx);
        g.cards.retain(|_, c| c.ctx != ctx);
        *g.cancels.entry(ctx).or_insert(0) += 1;
        self.cv.notify_all();
        Ok(())
    }

    fn is_valid(&self, ctx: CtxId) -> PcscResult<()> {
        let mut g = lock(&self.inner);
        g.check("is_valid")?;
        g.ctx_ok(ctx)
    }

    fn list_readers(&self, ctx: CtxId) -> PcscResult<Vec<String>> {
        let mut g = lock(&self.inner);
        g.check("list_readers")?;
        g.ctx_ok(ctx)?;
        if g.readers.is_empty() {
            return Err(ReturnCode::NoReadersAvailable);
        }
        Ok(g.readers.iter().map(|r| r.name.clone()).collect())
    }

    fn get_status_change(
        &self,
        ctx: CtxId,
        timeout: Option<Duration>,
        query: &[ReaderQuery],
        cancel: &AtomicBool,
    ) -> PcscResult<Vec<ReaderUpdate>> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut g = lock(&self.inner);
        g.check("get_status_change")?;
        g.ctx_ok(ctx)?;
        let start_cancels = g.cancels.get(&ctx).copied().unwrap_or(0);
        loop {
            if cancel.load(Ordering::Acquire)
                || g.cancels.get(&ctx).copied().unwrap_or(0) != start_cancels
            {
                return Err(ReturnCode::Cancelled);
            }
            g.ctx_ok(ctx)?;
            let mut changed = false;
            let updates: Vec<ReaderUpdate> = query
                .iter()
                .map(|q| {
                    let (mut ev, atr) = g.reader_state(&q.name);
                    let ignore = q.current_state & state::IGNORE != 0;
                    let cur = q.current_state & !state::CHANGED;
                    if !ignore && (q.current_state == state::UNAWARE || ev != cur) {
                        ev |= state::CHANGED;
                        changed = true;
                    }
                    ReaderUpdate {
                        name: q.name.clone(),
                        event_state: ev,
                        atr,
                    }
                })
                .collect();
            if changed {
                return Ok(updates);
            }
            let now = Instant::now();
            let wait = match deadline {
                Some(d) if d <= now => return Err(ReturnCode::Timeout),
                Some(d) => (d - now).min(TICK),
                None => TICK,
            };
            g = self
                .cv
                .wait_timeout(g, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn cancel(&self, ctx: CtxId) -> PcscResult<()> {
        let mut g = lock(&self.inner);
        g.check("cancel")?;
        g.ctx_ok(ctx)?;
        *g.cancels.entry(ctx).or_insert(0) += 1;
        self.cv.notify_all();
        Ok(())
    }

    fn connect(
        &self,
        ctx: CtxId,
        reader: &str,
        share: ShareMode,
        protocols: ProtocolMask,
    ) -> PcscResult<Connected> {
        let mut g = lock(&self.inner);
        g.check("connect")?;
        g.ctx_ok(ctx)?;
        let r = g
            .readers
            .iter()
            .find(|r| r.name == reader)
            .ok_or(ReturnCode::UnknownReader)?;
        let present = r.atr.is_some();
        let protocol = if share == ShareMode::Direct {
            None
        } else if !present {
            return Err(ReturnCode::NoSmartcard);
        } else if protocols.t1 {
            Some(Protocol::T1)
        } else if protocols.t0 {
            Some(Protocol::T0)
        } else if protocols.raw {
            Some(Protocol::Raw)
        } else {
            return Err(ReturnCode::InvalidValue);
        };
        let id = Self::mint(&mut g);
        g.cards.insert(
            id,
            FakeCard {
                ctx,
                reader: reader.to_owned(),
                protocol,
                in_tx: false,
            },
        );
        Ok(Connected { card: id, protocol })
    }

    fn reconnect(
        &self,
        card: CardId,
        _share: ShareMode,
        protocols: ProtocolMask,
        _init: Disposition,
    ) -> PcscResult<Option<Protocol>> {
        let mut g = lock(&self.inner);
        g.check("reconnect")?;
        let c = g.cards.get_mut(&card).ok_or(ReturnCode::InvalidHandle)?;
        let p = if protocols.t1 {
            Some(Protocol::T1)
        } else if protocols.t0 {
            Some(Protocol::T0)
        } else {
            c.protocol
        };
        c.protocol = p;
        Ok(p)
    }

    fn disconnect(&self, card: CardId, _disposition: Disposition) -> PcscResult<()> {
        let mut g = lock(&self.inner);
        g.check("disconnect")?;
        g.cards
            .remove(&card)
            .map(|_| ())
            .ok_or(ReturnCode::InvalidHandle)
    }

    fn begin_transaction(&self, card: CardId) -> PcscResult<()> {
        let mut g = lock(&self.inner);
        g.check("begin_transaction")?;
        let c = g.cards.get_mut(&card).ok_or(ReturnCode::InvalidHandle)?;
        if c.in_tx {
            return Err(ReturnCode::SharingViolation);
        }
        c.in_tx = true;
        Ok(())
    }

    fn end_transaction(&self, card: CardId, _disposition: Disposition) -> PcscResult<()> {
        let mut g = lock(&self.inner);
        g.check("end_transaction")?;
        let c = g.cards.get_mut(&card).ok_or(ReturnCode::InvalidHandle)?;
        if !c.in_tx {
            return Err(ReturnCode::NotTransacted);
        }
        c.in_tx = false;
        Ok(())
    }

    fn status(&self, card: CardId) -> PcscResult<CardStatusInfo> {
        let mut g = lock(&self.inner);
        g.check("status")?;
        let c = g.cards.get(&card).ok_or(ReturnCode::InvalidHandle)?;
        let (_, atr) = g.reader_state(&c.reader);
        Ok(CardStatusInfo {
            reader: c.reader.clone(),
            state: if atr.is_empty() {
                CardState::Absent
            } else {
                CardState::SpecificMode
            },
            protocol: c.protocol,
            atr,
        })
    }

    fn transmit(&self, card: CardId, send: &[u8], recv_cap: usize) -> Result<Vec<u8>, SizedError> {
        let mut g = lock(&self.inner);
        g.check("transmit").map_err(|c| (c, 0))?;
        let c = g.cards.get(&card).ok_or((ReturnCode::InvalidHandle, 0))?;
        if c.protocol.is_none() {
            return Err((ReturnCode::ProtoMismatch, 0));
        }
        g.log.push(send.to_vec());
        let resp = g
            .apdus
            .get(send)
            .cloned()
            .unwrap_or_else(|| vec![0x6D, 0x00]);
        if resp.len() > recv_cap {
            return Err((ReturnCode::InsufficientBuffer, resp.len()));
        }
        Ok(resp)
    }

    fn control(
        &self,
        card: CardId,
        code: u32,
        _input: &[u8],
        recv_cap: usize,
    ) -> Result<Vec<u8>, SizedError> {
        let mut g = lock(&self.inner);
        g.check("control").map_err(|c| (c, 0))?;
        if !g.cards.contains_key(&card) {
            return Err((ReturnCode::InvalidHandle, 0));
        }
        let resp = g
            .controls
            .get(&code)
            .cloned()
            .ok_or((ReturnCode::UnsupportedFeature, 0))?;
        if resp.len() > recv_cap {
            return Err((ReturnCode::InsufficientBuffer, resp.len()));
        }
        Ok(resp)
    }

    fn get_attrib(&self, card: CardId, attr: u32) -> PcscResult<Vec<u8>> {
        let mut g = lock(&self.inner);
        g.check("get_attrib")?;
        let c = g.cards.get(&card).ok_or(ReturnCode::InvalidHandle)?;
        match attr {
            0x0009_0303 => Ok(g.reader_state(&c.reader).1),
            0x7FFF_0003 => {
                let mut v = c.reader.clone().into_bytes();
                v.push(0);
                Ok(v)
            }
            _ => Err(ReturnCode::UnsupportedFeature),
        }
    }

    fn set_attrib(&self, card: CardId, _attr: u32, _data: &[u8]) -> PcscResult<()> {
        let mut g = lock(&self.inner);
        g.check("set_attrib")?;
        if g.cards.contains_key(&card) {
            Ok(())
        } else {
            Err(ReturnCode::InvalidHandle)
        }
    }
}
