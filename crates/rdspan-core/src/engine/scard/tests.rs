//! Backend tests over [`FakePcsc`], going through real MS-RDPESC PDU types: raw bytes are
//! decoded with `ScardCall::decode`, typed calls are built from the crate's structures, and
//! every completion is encoded to RDPDR bytes and inspected there.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ironrdp_core::{ReadCursor, encode_vec};
use ironrdp_rdpdr::pdu::efs::{DeviceIoRequest, MajorFunction, MinorFunction};
use ironrdp_rdpdr::pdu::esc::{
    CardProtocol, CardStateFlags, ConnectCommon, ContextAndStringCall, ControlCall,
    EstablishContextCall, GetAttribCall, GetDeviceTypeIdCall, GetTransmitCountCall,
    ListReaderGroupsCall, ListReadersCall, LocateCardsAtrMask, LocateCardsByAtrCall, ReadCacheCall,
    ReadCacheCommon, ReaderStateCommonCall, ScardAccessStartedEventCall, Scope, StatusCall,
};

use super::*;

const READER: &str = "Fake Reader 0";
const ATR: [u8; 8] = [0x3B, 0x6D, 0x00, 0x00, 0x80, 0x31, 0x80, 0x65];
const BAD_HANDLE: u32 = 0x8010_0003;

struct Rig {
    be: ScardBackend,
    fake: Arc<FakePcsc>,
    notified: Arc<AtomicUsize>,
    next_id: u32,
}

fn rig() -> Rig {
    let fake = Arc::new(FakePcsc::new());
    let notified = Arc::new(AtomicUsize::new(0));
    let n = Arc::clone(&notified);
    let be = ScardBackend::new(
        Arc::clone(&fake) as Arc<dyn PcscApi>,
        Arc::new(move || {
            n.fetch_add(1, Ordering::SeqCst);
        }),
    );
    Rig {
        be,
        fake,
        notified,
        next_id: 1,
    }
}

/// A decoded completion: RDPDR io status, return code and the RPCE payload.
struct Out {
    io_status: u32,
    payload: Vec<u8>,
}

impl Out {
    fn rc(&self) -> u32 {
        self.u32_at(0)
    }

    fn u32_at(&self, off: usize) -> u32 {
        let b: [u8; 4] = self.payload[off..off + 4]
            .try_into()
            .expect("payload too short");
        u32::from_le_bytes(b)
    }

    fn contains(&self, needle: &[u8]) -> bool {
        self.payload.windows(needle.len()).any(|w| w == needle)
    }
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn decode(resp: Resp) -> Out {
    let bytes = encode_vec(&RdpdrPdu::DeviceControlResponse(resp)).expect("encode response");
    let io_status = u32::from_le_bytes(bytes[12..16].try_into().expect("io status"));
    let out_len = u32::from_le_bytes(bytes[16..20].try_into().expect("length")) as usize;
    let payload = if out_len >= 16 {
        bytes[20 + 16..20 + out_len].to_vec()
    } else {
        Vec::new()
    };
    Out { io_status, payload }
}

impl Rig {
    fn req(&mut self, ioctl: ScardIoCtlCode, out_len: u32) -> Req {
        let id = self.next_id;
        self.next_id += 1;
        DeviceControlRequest {
            header: DeviceIoRequest {
                device_id: 1,
                file_id: 0,
                completion_id: id,
                major_function: MajorFunction::DeviceControl,
                minor_function: MinorFunction::from(0),
            },
            output_buffer_length: out_len,
            input_buffer_length: 0,
            io_control_code: ioctl,
        }
    }

    /// Run a call that must answer immediately.
    fn now(&mut self, ioctl: ScardIoCtlCode, call: ScardCall) -> Out {
        let req = self.req(ioctl, 65_536);
        let mut v = self.be.handle_call(req, call);
        assert_eq!(v.len(), 1, "{ioctl:?} must complete immediately");
        decode(v.remove(0))
    }

    /// Run a call that completes on a worker; wait for it.
    fn later(&mut self, ioctl: ScardIoCtlCode, call: ScardCall) -> Out {
        let req = self.req(ioctl, 65_536);
        let v = self.be.handle_call(req, call);
        assert!(v.is_empty(), "{ioctl:?} must be deferred");
        self.wait_one()
    }

    fn wait_one(&mut self) -> Out {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let mut v = self.be.poll();
            if !v.is_empty() {
                assert_eq!(v.len(), 1);
                return decode(v.remove(0));
            }
            assert!(Instant::now() < end, "timed out waiting for a completion");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn establish(&mut self) -> ScardContext {
        let o = self.now(
            ScardIoCtlCode::EstablishContext,
            ScardCall::EstablishContextCall(EstablishContextCall {
                scope: Scope::System,
            }),
        );
        assert_eq!(o.rc(), 0);
        // rc | cb | ptr | len | bytes
        assert_eq!(o.u32_at(12), 8, "8-byte context");
        ScardContext::from_opaque(&o.payload[16..24]).expect("context")
    }

    fn connect(
        &mut self,
        ctx: ScardContext,
        reader: &str,
        share: u32,
    ) -> (Out, Option<ScardHandle>) {
        let o = self.later(
            ScardIoCtlCode::ConnectW,
            ScardCall::ConnectCall(ConnectCall {
                reader: reader.to_owned(),
                common: ConnectCommon {
                    context: ctx,
                    share_mode: share,
                    preferred_protocols: CardProtocol::from_bits_retain(3),
                },
            }),
        );
        let h = lock(&self.be.shared.tables)
            .cards
            .keys()
            .max()
            .map(|id| card_wire(ctx, *id));
        (o, h)
    }
}

fn state_for(name: &str, current: u32) -> ReaderState {
    ReaderState {
        reader: name.to_owned(),
        common: ReaderStateCommonCall {
            current_state: CardStateFlags::from_bits_retain(current),
            event_state: CardStateFlags::from_bits_retain(0),
            atr_length: 0,
            atr: [0; 36],
        },
    }
}

fn gsc(ctx: ScardContext, timeout: u32, states: Vec<ReaderState>) -> ScardCall {
    ScardCall::GetStatusChangeCall(GetStatusChangeCall {
        context: ctx,
        timeout,
        states_ptr_length: 0,
        states_ptr: 0,
        states_length: len32(states.len()),
        states,
    })
}

fn xmit(handle: ScardHandle, apdu: &[u8], recv: u32) -> ScardCall {
    ScardCall::TransmitCall(TransmitCall {
        handle,
        send_pci: SCardIORequest {
            protocol: CardProtocol::from_bits_retain(2),
            extra_bytes_length: 0,
            extra_bytes: Vec::new(),
        },
        send_length: len32(apdu.len()),
        send_buffer: apdu.to_vec(),
        recv_pci: None,
        recv_buffer_is_null: false,
        recv_length: recv,
    })
}

fn list_readers(ctx: ScardContext) -> ScardCall {
    ScardCall::ListReadersCall(ListReadersCall {
        context: ctx,
        groups_ptr_length: 0,
        groups_length: 0,
        groups_ptr: 0,
        groups: Vec::new(),
        readers_is_null: false,
        readers_size: AUTOALLOCATE,
    })
}

fn hcard(h: ScardHandle, disposition: u32) -> ScardCall {
    ScardCall::HCardAndDispositionCall(HCardAndDispositionCall {
        handle: h,
        disposition,
    })
}

#[test]
fn raw_pdu_establish_context_decodes_and_completes() {
    // RPCE stream header + type header + `Scope::System`.
    let mut raw = vec![1, 0x10, 8, 0, 0xCC, 0xCC, 0xCC, 0xCC];
    raw.extend_from_slice(&4u32.to_le_bytes());
    raw.extend_from_slice(&0u32.to_le_bytes());
    raw.extend_from_slice(&2u32.to_le_bytes());
    let call = ScardCall::decode(ScardIoCtlCode::EstablishContext, &mut ReadCursor::new(&raw))
        .expect("decode");
    assert!(matches!(call, ScardCall::EstablishContextCall(_)));
    let mut r = rig();
    let o = r.now(ScardIoCtlCode::EstablishContext, call);
    assert_eq!((o.io_status, o.rc()), (0, 0));
    assert_eq!(r.fake.context_count(), 1);
}

#[test]
fn establish_list_connect_transmit_disconnect_round_trip() {
    let mut r = rig();
    r.fake.add_reader(READER);
    r.fake.insert_card(READER, &ATR);
    r.fake
        .script_apdu(&[0x00, 0xA4, 0x04, 0x00, 0x00], &[0x61, 0x10]);
    let ctx = r.establish();

    // ListReadersW: the name arrives as a UTF-16 multistring.
    let o = r.later(ScardIoCtlCode::ListReadersW, list_readers(ctx));
    assert_eq!((o.io_status, o.rc()), (0, 0));
    assert!(o.contains(&utf16(READER)));
    // ANSI variant answers in ANSI.
    let o = r.later(ScardIoCtlCode::ListReadersA, list_readers(ctx));
    assert!(o.contains(READER.as_bytes()) && !o.contains(&utf16(READER)));
    // A zero-length buffer is a size probe.
    let probe = ScardCall::ListReadersCall(ListReadersCall {
        readers_is_null: true,
        readers_size: 0,
        ..match list_readers(ctx) {
            ScardCall::ListReadersCall(c) => c,
            _ => unreachable!(),
        }
    });
    let o = r.later(ScardIoCtlCode::ListReadersW, probe);
    assert_eq!(o.rc(), 0);
    assert_eq!(
        o.u32_at(4) as usize,
        utf16(READER).len() + 2 + 2,
        "cBytes of the multistring"
    );

    // Connect shared, T=0|T=1: T=1 is picked.
    let (o, handle) = r.connect(ctx, READER, 2);
    assert_eq!(o.rc(), 0);
    assert_eq!(o.u32_at(20), 2, "active protocol T=1");
    let handle = handle.expect("card handle");

    // Transmit goes to the card and back.
    let o = r.later(
        ScardIoCtlCode::Transmit,
        xmit(handle, &[0x00, 0xA4, 0x04, 0x00, 0x00], 258),
    );
    assert_eq!(o.rc(), 0);
    assert!(o.contains(&[0x61, 0x10]));
    assert_eq!(
        r.fake.transmitted(),
        vec![vec![0x00, 0xA4, 0x04, 0x00, 0x00]]
    );
    let o = r.now(
        ScardIoCtlCode::GetTransmitCount,
        ScardCall::GetTransmitCountCall(GetTransmitCountCall { handle }),
    );
    assert_eq!((o.rc(), o.u32_at(4)), (0, 1));

    // Status (Unicode): reader name and ATR.
    let o = r.later(
        ScardIoCtlCode::StatusW,
        ScardCall::StatusCall(StatusCall {
            handle,
            reader_names_is_null: false,
            reader_length: AUTOALLOCATE,
            atr_length: 32,
        }),
    );
    assert_eq!(o.rc(), 0);
    assert!(o.contains(&utf16(READER)) && o.contains(&ATR));

    // Transactions, then disconnect removes the handle.
    assert_eq!(
        r.later(ScardIoCtlCode::BeginTransaction, hcard(handle, 0))
            .rc(),
        0
    );
    assert_eq!(
        r.later(ScardIoCtlCode::EndTransaction, hcard(handle, 0))
            .rc(),
        0
    );
    assert_eq!(
        r.later(ScardIoCtlCode::Disconnect, hcard(handle, 0)).rc(),
        0
    );
    assert_eq!(r.fake.card_count(), 0);
    let o = r.now(
        ScardIoCtlCode::GetTransmitCount,
        ScardCall::GetTransmitCountCall(GetTransmitCountCall { handle }),
    );
    assert_eq!(o.rc(), BAD_HANDLE, "handle is gone");

    // ReleaseContext releases it in PC/SC.
    let o = r.later(
        ScardIoCtlCode::ReleaseContext,
        ScardCall::ContextCall(ContextCall { context: ctx }),
    );
    assert_eq!(o.rc(), 0);
    assert_eq!(r.fake.context_count(), 0);
    assert!(
        r.notified.load(Ordering::SeqCst) >= 6,
        "workers notified the session"
    );
}

#[test]
fn status_change_reports_change_and_pnp_notification() {
    let mut r = rig();
    r.fake.add_reader(READER);
    r.fake.insert_card(READER, &ATR);
    let ctx = r.establish();
    let pnp = || state_for(api::PNP_READER, 0);

    // First poll with UNAWARE answers at once: card present, counters in the high word.
    let o = r.later(
        ScardIoCtlCode::GetStatusChangeW,
        gsc(ctx, 1000, vec![pnp(), state_for(READER, 0)]),
    );
    assert_eq!(o.rc(), 0);
    assert_eq!(o.u32_at(4), 2, "two reader states");
    // rc | cReaders | ptr | cReaders | { current, event, cbAtr, atr[36] } x 2
    let pnp_event = o.u32_at(20);
    let card_event = o.u32_at(16 + 48 + 4);
    assert_eq!(
        pnp_event,
        (1 << 16) | state::CHANGED,
        "reader arrival counted"
    );
    assert_eq!(
        card_event,
        (1 << 16) | state::CHANGED | state::PRESENT,
        "card present, changed"
    );
    assert_eq!(o.u32_at(16 + 48 + 8), 8, "ATR length");
    assert_eq!(&o.payload[16 + 48 + 12..16 + 48 + 20], &ATR);

    // Same state again: it parks (no completion yet) until the card is pulled.
    let known = |ev: u32| ev & !state::CHANGED;
    let req = r.req(ScardIoCtlCode::GetStatusChangeW, 65_536);
    let v = r.be.handle_call(
        req,
        gsc(
            ctx,
            10_000,
            vec![
                state_for(api::PNP_READER, known(pnp_event)),
                state_for(READER, known(card_event)),
            ],
        ),
    );
    assert!(v.is_empty());
    std::thread::sleep(Duration::from_millis(80));
    assert!(r.be.poll().is_empty(), "nothing changed, still parked");
    assert_eq!(r.be.pending(), 1);
    r.fake.remove_card(READER);
    let o = r.wait_one();
    assert_eq!(o.rc(), 0);
    assert_eq!(
        o.u32_at(16 + 48 + 4),
        (2 << 16) | state::CHANGED | state::EMPTY,
        "card removal reported"
    );
    // A new reader shows on the PnP pseudo reader only.
    let req = r.req(ScardIoCtlCode::GetStatusChangeW, 65_536);
    let v = r.be.handle_call(
        req,
        gsc(
            ctx,
            10_000,
            vec![state_for(api::PNP_READER, known(pnp_event))],
        ),
    );
    assert!(v.is_empty());
    r.fake.add_reader("Second Reader");
    let o = r.wait_one();
    assert_eq!(o.u32_at(20), (2 << 16) | state::CHANGED);
}

#[test]
fn status_change_timeout_is_reported() {
    let mut r = rig();
    r.fake.add_reader(READER);
    let ctx = r.establish();
    let first = r.later(
        ScardIoCtlCode::GetStatusChangeA,
        gsc(ctx, 100, vec![state_for(READER, 0)]),
    );
    let ev = first.u32_at(20) & !state::CHANGED;
    let t0 = Instant::now();
    let o = r.later(
        ScardIoCtlCode::GetStatusChangeA,
        gsc(ctx, 120, vec![state_for(READER, ev)]),
    );
    assert_eq!(o.rc(), 0x8010_000A, "SCARD_E_TIMEOUT");
    // Like the Windows backend, the timeout still carries the sampled states: nothing
    // changed, so event = current without CHANGED, counter kept.
    assert_eq!(o.u32_at(4), 1, "one reader state");
    assert_eq!(o.u32_at(16), ev, "current state echoed");
    assert_eq!(o.u32_at(20), ev, "event state = current, CHANGED cleared");
    assert!(t0.elapsed() >= Duration::from_millis(100));
}

#[test]
fn cancel_unblocks_a_pending_status_change() {
    let mut r = rig();
    r.fake.add_reader(READER);
    let ctx = r.establish();
    let first = r.later(
        ScardIoCtlCode::GetStatusChangeW,
        gsc(ctx, 100, vec![state_for(READER, 0)]),
    );
    let ev = first.u32_at(20) & !state::CHANGED;
    // INFINITE wait on an unchanged reader.
    let req = r.req(ScardIoCtlCode::GetStatusChangeW, 65_536);
    assert!(
        r.be.handle_call(req, gsc(ctx, INFINITE, vec![state_for(READER, ev)]))
            .is_empty()
    );
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(r.be.pending(), 1);
    assert!(r.be.poll().is_empty());

    let c = r.now(
        ScardIoCtlCode::Cancel,
        ScardCall::ContextCall(ContextCall { context: ctx }),
    );
    assert_eq!(c.rc(), 0);
    let o = r.wait_one();
    assert_eq!(o.rc(), 0x8010_0002, "SCARD_E_CANCELLED");
    assert_eq!(o.io_status, 0, "the error travels in the return code");
    assert_eq!(r.be.pending(), 0);
}

#[test]
fn reset_cancels_workers_drops_their_completions_and_releases_handles() {
    let mut r = rig();
    r.fake.add_reader(READER);
    let ctx = r.establish();
    let req = r.req(ScardIoCtlCode::GetStatusChangeW, 65_536);
    // Unknown reader state with INFINITE timeout parks forever.
    let first = r.later(
        ScardIoCtlCode::GetStatusChangeW,
        gsc(ctx, 100, vec![state_for(READER, 0)]),
    );
    let ev = first.u32_at(20) & !state::CHANGED;
    assert!(
        r.be.handle_call(req, gsc(ctx, INFINITE, vec![state_for(READER, ev)]))
            .is_empty()
    );
    r.be.reset();
    assert_eq!(r.be.pending(), 0);
    let end = Instant::now() + Duration::from_secs(3);
    while r.fake.context_count() != 0 {
        assert!(Instant::now() < end, "context was not released");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(60));
    assert!(r.be.poll().is_empty(), "stale completion is dropped");
    // The old handle is unknown now.
    let o = r.now(ScardIoCtlCode::ListReadersW, list_readers(ctx));
    assert_eq!(o.rc(), BAD_HANDLE);
}

#[test]
fn errors_become_return_codes_never_dropped_requests() {
    let mut r = rig();

    // No readers: SCARD_E_NO_READERS_AVAILABLE, io status still success.
    let ctx = r.establish();
    let o = r.later(ScardIoCtlCode::ListReadersW, list_readers(ctx));
    assert_eq!((o.io_status, o.rc()), (0, 0x8010_002E));

    // Unknown context handle.
    let bogus = ScardContext::from_native(0xDEAD);
    for (ioctl, call) in [
        (ScardIoCtlCode::ListReadersW, list_readers(bogus)),
        (
            ScardIoCtlCode::GetStatusChangeW,
            gsc(bogus, 10, vec![state_for(READER, 0)]),
        ),
        (
            ScardIoCtlCode::ConnectW,
            ScardCall::ConnectCall(ConnectCall {
                reader: READER.into(),
                common: ConnectCommon {
                    context: bogus,
                    share_mode: 2,
                    preferred_protocols: CardProtocol::from_bits_retain(3),
                },
            }),
        ),
        (
            ScardIoCtlCode::ReleaseContext,
            ScardCall::ContextCall(ContextCall { context: bogus }),
        ),
    ] {
        let o = r.now(ioctl, call);
        assert_eq!((o.io_status, o.rc()), (0, BAD_HANDLE), "{ioctl:?}");
    }

    // Context error from PC/SC (no service) is passed through and nothing is recorded.
    r.fake.fail_next("establish", ReturnCode::NoService);
    let o = r.now(
        ScardIoCtlCode::EstablishContext,
        ScardCall::EstablishContextCall(EstablishContextCall { scope: Scope::User }),
    );
    assert_eq!(o.rc(), 0x8010_001D);
    assert_eq!(lock(&r.be.shared.tables).contexts.len(), 1);

    // A server buffer that cannot hold the reply: STATUS_BUFFER_TOO_SMALL, no leak.
    let req = r.req(ScardIoCtlCode::EstablishContext, 1);
    let v = r.be.handle_call(
        req,
        ScardCall::EstablishContextCall(EstablishContextCall { scope: Scope::User }),
    );
    assert_eq!(
        decode(v.into_iter().next().expect("response")).io_status,
        0xC000_0023
    );
    assert_eq!(r.fake.context_count(), 1);

    // Connect errors.
    r.fake.add_reader(READER);
    let (o, h) = r.connect(ctx, READER, 2);
    assert_eq!(
        (o.rc(), h.is_none()),
        (0x8010_000C, true),
        "SCARD_E_NO_SMARTCARD"
    );
    let (o, _) = r.connect(ctx, "Nope", 2);
    assert_eq!(o.rc(), 0x8010_0009, "SCARD_E_UNKNOWN_READER");
    let o = r.now(
        ScardIoCtlCode::ConnectW,
        ScardCall::ConnectCall(ConnectCall {
            reader: READER.into(),
            common: ConnectCommon {
                context: ctx,
                share_mode: 9,
                preferred_protocols: CardProtocol::from_bits_retain(3),
            },
        }),
    );
    assert_eq!(o.rc(), 0x8010_0011, "SCARD_E_INVALID_VALUE");

    // Transmit errors: card removed, and a response larger than the caller's buffer.
    r.fake.insert_card(READER, &ATR);
    r.fake.script_apdu(&[0xCA], &vec![0xAA; 300]);
    let (_, h) = r.connect(ctx, READER, 2);
    let h = h.expect("handle");
    r.fake.fail_next("transmit", ReturnCode::RemovedCard);
    assert_eq!(
        r.later(ScardIoCtlCode::Transmit, xmit(h, &[0xCA], 258))
            .rc(),
        0x8010_0069
    );
    let o = r.later(ScardIoCtlCode::Transmit, xmit(h, &[0xCA], 258));
    assert_eq!(o.rc(), 0x8010_0008, "SCARD_E_INSUFFICIENT_BUFFER");
    // A handle presented with another context is rejected.
    let other = r.establish();
    let foreign = card_wire(other, card_id(&h));
    let o = r.now(
        ScardIoCtlCode::GetTransmitCount,
        ScardCall::GetTransmitCountCall(GetTransmitCountCall { handle: foreign }),
    );
    assert_eq!(o.rc(), BAD_HANDLE);
    // Direct connection (no protocol): refused with a code instead of panicking in pcsc.
    let (o, d) = r.connect(ctx, READER, 3);
    assert_eq!((o.rc(), o.u32_at(20)), (0, 0), "no active protocol");
    let o = r.later(
        ScardIoCtlCode::Transmit,
        xmit(d.expect("direct handle"), &[0xCA], 258),
    );
    assert_eq!(o.rc(), 0x8010_000F, "SCARD_E_PROTO_MISMATCH");
}

#[test]
fn fixed_answers_for_cache_icon_groups_type_and_admin() {
    let mut r = rig();
    r.fake.add_reader(READER);
    let ctx = r.establish();

    let o = r.now(
        ScardIoCtlCode::ListReaderGroupsW,
        ScardCall::ListReaderGroupsCall(ListReaderGroupsCall {
            context: ctx,
            groups_is_null: false,
            groups_size: AUTOALLOCATE,
        }),
    );
    assert_eq!(o.rc(), 0);
    assert!(o.contains(&utf16(DEFAULT_GROUP)));

    let o = r.later(
        ScardIoCtlCode::GetDeviceTypeId,
        ScardCall::GetDeviceTypeIdCall(GetDeviceTypeIdCall {
            context: ctx,
            reader_ptr: 0,
            reader_name: READER.into(),
        }),
    );
    assert_eq!((o.rc(), o.u32_at(4)), (0, 0x20));
    let o = r.later(
        ScardIoCtlCode::GetDeviceTypeId,
        ScardCall::GetDeviceTypeIdCall(GetDeviceTypeIdCall {
            context: ctx,
            reader_ptr: 0,
            reader_name: "Other".into(),
        }),
    );
    assert_eq!(o.rc(), 0x8010_0009);

    let o = r.now(
        ScardIoCtlCode::ReadCacheW,
        ScardCall::ReadCacheCall(ReadCacheCall {
            lookup_name: "x".into(),
            common: ReadCacheCommon {
                context: ctx,
                card_uuid: vec![0; 16],
                freshness_counter: 0,
                data_is_null: false,
                data_len: 100,
            },
        }),
    );
    assert_eq!(o.rc(), 0x8010_0070, "SCARD_W_CACHE_ITEM_NOT_FOUND");

    let o = r.now(
        ScardIoCtlCode::GetReaderIcon,
        ScardCall::GetReaderIconCall(GetReaderIconCall {
            context: ctx,
            reader_name: READER.into(),
        }),
    );
    assert_eq!(o.rc(), 0x8010_0024);

    let o = r.now(
        ScardIoCtlCode::ForgetReaderW,
        ScardCall::ContextAndStringCall(ContextAndStringCall {
            context: ctx,
            sz: READER.into(),
        }),
    );
    assert_eq!(o.rc(), 0x8010_0022);

    let o = r.now(
        ScardIoCtlCode::AccessStartedEvent,
        ScardCall::AccessStartedEventCall(ScardAccessStartedEventCall),
    );
    assert_eq!(o.rc(), 0);
    let o = r.now(ScardIoCtlCode::ReleaseTartedEvent, ScardCall::Unsupported);
    assert_eq!(o.rc(), 0);
    let o = r.later(
        ScardIoCtlCode::IsValidContext,
        ScardCall::ContextCall(ContextCall { context: ctx }),
    );
    assert_eq!(o.rc(), 0);
}

#[test]
fn control_attrib_and_locate_by_atr() {
    let mut r = rig();
    r.fake.add_reader(READER);
    r.fake.insert_card(READER, &ATR);
    r.fake.script_control(0x0031_3520, &[1, 2, 3]);
    let ctx = r.establish();
    let (_, h) = r.connect(ctx, READER, 2);
    let h = h.expect("handle");

    let o = r.later(
        ScardIoCtlCode::Control,
        ScardCall::ControlCall(ControlCall {
            handle: h,
            control_code: 0x0031_3520,
            in_buffer: vec![],
            out_buffer_is_null: false,
            out_buffer_size: 16,
        }),
    );
    assert_eq!(o.rc(), 0);
    assert!(o.contains(&[1, 2, 3]));
    let o = r.later(
        ScardIoCtlCode::Control,
        ScardCall::ControlCall(ControlCall {
            handle: h,
            control_code: 0x0031_3524,
            in_buffer: vec![],
            out_buffer_is_null: false,
            out_buffer_size: 16,
        }),
    );
    assert_eq!(o.rc(), 0x8010_0022);

    let o = r.later(
        ScardIoCtlCode::GetAttrib,
        ScardCall::GetAttribCall(GetAttribCall {
            handle: h,
            attr_id: 0x0009_0303,
            attr_is_null: false,
            attr_length: 64,
        }),
    );
    assert_eq!(o.rc(), 0);
    assert!(o.contains(&ATR));
    let o = r.later(
        ScardIoCtlCode::GetAttrib,
        ScardCall::GetAttribCall(GetAttribCall {
            handle: h,
            attr_id: 0x0009_0303,
            attr_is_null: false,
            attr_length: 2,
        }),
    );
    assert_eq!(o.rc(), 0x8010_0008, "buffer smaller than the attribute");

    // LocateCardsByATR: mask the first four bytes.
    let mut atr = [0u8; 36];
    atr[..8].copy_from_slice(&ATR);
    let mut mask = [0u8; 36];
    mask[..4].fill(0xFF);
    let mut short = [0u8; 36];
    short[..4].copy_from_slice(&ATR[..4]);
    let call = |len: u32, a: [u8; 36]| {
        ScardCall::LocateCardsByAtrCall(LocateCardsByAtrCall {
            context: ctx,
            atr_masks_ptr_length: 1,
            atr_masks_ptr: 1,
            atr_masks_length: 1,
            atr_masks: vec![LocateCardsAtrMask {
                atr_length: len,
                atr: a,
                mask,
            }],
            states_ptr_length: 1,
            states_ptr: 1,
            states_length: 1,
            states: vec![state_for(READER, 0)],
        })
    };
    // Same length as the card ATR: the masked prefix matches.
    let mut full_mask = mask;
    full_mask[..8].fill(0xFF);
    let o = r.later(
        ScardIoCtlCode::LocateCardsByAtrW,
        ScardCall::LocateCardsByAtrCall(LocateCardsByAtrCall {
            context: ctx,
            atr_masks_ptr_length: 1,
            atr_masks_ptr: 1,
            atr_masks_length: 1,
            atr_masks: vec![LocateCardsAtrMask {
                atr_length: 8,
                atr,
                mask: full_mask,
            }],
            states_ptr_length: 1,
            states_ptr: 1,
            states_length: 1,
            states: vec![state_for(READER, 0)],
        }),
    );
    assert_eq!(o.rc(), 0);
    let ev = o.u32_at(20);
    assert_eq!(
        ev & 0xFFFF,
        state::PRESENT | state::ATRMATCH | state::CHANGED
    );
    // Different ATR length: no match.
    let o = r.later(ScardIoCtlCode::LocateCardsByAtrW, call(4, short));
    assert_eq!(o.u32_at(20) & state::ATRMATCH, 0);
    assert_eq!(o.u32_at(20) & state::PRESENT, state::PRESENT);
}

#[test]
fn atr_mask_matching() {
    let mut atr = [0u8; 36];
    atr[..3].copy_from_slice(&[0x3B, 0x80, 0x01]);
    let mut mask = [0u8; 36];
    mask[..3].copy_from_slice(&[0xFF, 0xF0, 0xFF]);
    let m = LocateCardsAtrMask {
        atr_length: 3,
        atr,
        mask,
    };
    assert!(atr_matches(&[0x3B, 0x8F, 0x01], &m));
    assert!(!atr_matches(&[0x3B, 0x7F, 0x01], &m));
    assert!(!atr_matches(&[0x3B, 0x80], &m));
}

#[test]
fn release_and_disconnect_survive_a_full_worker_pool() {
    let mut r = rig();
    r.fake.add_reader(READER);
    r.fake.insert_card(READER, &ATR);
    let ctx = r.establish();
    let (_, h) = r.connect(ctx, READER, 2);
    let h = h.expect("handle");

    // The pool is full: ordinary calls fail with NoMemory ...
    fill_pool(&r);
    let o = r.now(ScardIoCtlCode::ListReadersW, list_readers(ctx));
    assert_eq!(o.rc(), 0x8010_0006, "SCARD_E_NO_MEMORY");
    // ... but Disconnect still releases the card in PC/SC, on a cleanup thread.
    fill_pool(&r);
    let o = r.now(ScardIoCtlCode::Disconnect, hcard(h, 0));
    assert_eq!(o.rc(), 0);
    wait_until(|| r.fake.card_count() == 0, "card released");
    wait_until(
        || lock(&r.be.shared.tables).cards.is_empty(),
        "handle forgotten",
    );
    // And so does ReleaseContext.
    fill_pool(&r);
    let o = r.now(
        ScardIoCtlCode::ReleaseContext,
        ScardCall::ContextCall(ContextCall { context: ctx }),
    );
    assert_eq!(o.rc(), 0);
    wait_until(|| r.fake.context_count() == 0, "context released");
    wait_until(
        || lock(&r.be.shared.tables).contexts.is_empty(),
        "context forgotten",
    );
}

fn fill_pool(r: &Rig) {
    r.be.shared.live.store(MAX_PENDING, Ordering::SeqCst);
}

fn wait_until(mut f: impl FnMut() -> bool, what: &str) {
    let end = Instant::now() + Duration::from_secs(3);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn live_worker_count_returns_to_zero() {
    let mut r = rig();
    r.fake.add_reader(READER);
    let ctx = r.establish();
    for _ in 0..5 {
        r.later(ScardIoCtlCode::ListReadersW, list_readers(ctx));
    }
    wait_until(
        || r.be.shared.live.load(Ordering::SeqCst) == 0,
        "workers finished",
    );
}

#[test]
fn disconnect_failure_with_dead_service_still_forgets_the_handle() {
    let mut r = rig();
    r.fake.add_reader(READER);
    r.fake.insert_card(READER, &ATR);
    let ctx = r.establish();
    let (_, h) = r.connect(ctx, READER, 2);
    let h = h.expect("handle");
    r.fake.fail_next("disconnect", ReturnCode::NoService);
    let o = r.later(ScardIoCtlCode::Disconnect, hcard(h, 0));
    assert_eq!(o.rc(), 0x8010_001D);
    assert!(lock(&r.be.shared.tables).cards.is_empty());
}

#[test]
fn connect_reply_must_fit_before_the_card_is_touched() {
    let mut r = rig();
    r.fake.add_reader(READER);
    r.fake.insert_card(READER, &ATR);
    let ctx = r.establish();
    let req = r.req(ScardIoCtlCode::ConnectW, 8);
    let v = r.be.handle_call(
        req,
        ScardCall::ConnectCall(ConnectCall {
            reader: READER.into(),
            common: ConnectCommon {
                context: ctx,
                share_mode: 2,
                preferred_protocols: CardProtocol::from_bits_retain(3),
            },
        }),
    );
    assert_eq!(
        decode(v.into_iter().next().expect("reply")).io_status,
        0xC000_0023
    );
    assert_eq!(r.fake.card_count(), 0, "no connected card leaked");
}

#[test]
fn transmit_checks_protocol_and_control_reports_length() {
    let mut r = rig();
    r.fake.add_reader(READER);
    r.fake.insert_card(READER, &ATR);
    r.fake.script_control(0x0031_3520, &[1, 2, 3, 4, 5]);
    let ctx = r.establish();
    let (_, h) = r.connect(ctx, READER, 2);
    let h = h.expect("handle");

    // Active protocol is T=1; an I/O request for T=0 is a mismatch and never reaches the card.
    let mut c = match xmit(h, &[0x00, 0xA4], 258) {
        ScardCall::TransmitCall(c) => c,
        _ => unreachable!(),
    };
    c.send_pci.protocol = CardProtocol::from_bits_retain(1);
    let o = r.later(ScardIoCtlCode::Transmit, ScardCall::TransmitCall(c.clone()));
    assert_eq!(o.rc(), 0x8010_000F, "SCARD_E_PROTO_MISMATCH");
    assert!(r.fake.transmitted().is_empty());
    // With a receive PCI the active protocol is echoed.
    c.send_pci.protocol = CardProtocol::from_bits_retain(2);
    c.recv_pci = Some(SCardIORequest {
        protocol: CardProtocol::from_bits_retain(2),
        extra_bytes_length: 0,
        extra_bytes: Vec::new(),
    });
    let o = r.later(ScardIoCtlCode::Transmit, ScardCall::TransmitCall(c));
    assert_eq!(o.rc(), 0);
    assert!(o.contains(&2u32.to_le_bytes()));

    // Control with a buffer that is too small reports the real length.
    for (null, size) in [(false, 2u32), (true, 0)] {
        let o = r.later(
            ScardIoCtlCode::Control,
            ScardCall::ControlCall(ControlCall {
                handle: h,
                control_code: 0x0031_3520,
                in_buffer: vec![],
                out_buffer_is_null: null,
                out_buffer_size: size,
            }),
        );
        assert_eq!(o.rc(), if null { 0 } else { 0x8010_0008 });
        assert_eq!(o.u32_at(4), 5, "required length");
    }
}
