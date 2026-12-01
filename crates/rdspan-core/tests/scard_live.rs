//! Live smart card redirection checks against a real `pcscd` (no reader needed).
//!
//! Opt-in: `RDSPAN_TEST_PCSC=1 cargo test -p rdspan-core --features smartcard --test
//! scard_live -- --nocapture`. If no daemon answers, the test starts `pcscd --foreground`
//! itself (binary from `RDSPAN_PCSCD`, default `pcscd`; arguments from `RDSPAN_PCSCD_ARGS`,
//! default `--foreground --disable-polkit`) and stops it afterwards. With zero
//! readers it checks: context establishment, the "no readers" code through the real PDU
//! encoders, a PnP `GetStatusChange` that returns and one that is cancelled while parked.
#![cfg(feature = "smartcard")]

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ironrdp_core::encode_vec;
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{
    DeviceControlRequest, DeviceControlResponse, DeviceIoRequest, MajorFunction, MinorFunction,
};
use ironrdp_rdpdr::pdu::esc::{
    CardStateFlags, ContextCall, EstablishContextCall, GetStatusChangeCall, ListReadersCall,
    ReaderState, ReaderStateCommonCall, ReturnCode, ScardCall, ScardContext, ScardIoCtlCode, Scope,
};
use rdspan_core::engine::scard::api::{PNP_READER, PcscApi, ReaderQuery};
use rdspan_core::engine::scard::{RealPcsc, ScardBackend};

fn enabled() -> bool {
    std::env::var("RDSPAN_TEST_PCSC").is_ok_and(|v| v == "1")
}

struct Daemon(Option<Child>);

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
            println!("pcscd stopped");
        }
    }
}

fn reachable() -> bool {
    let api = RealPcsc::new();
    match api.establish(Scope::System) {
        Ok(c) => {
            let _ = api.release(c);
            true
        }
        Err(_) => false,
    }
}

fn ensure_daemon() -> Daemon {
    if reachable() {
        println!("using the running pcscd");
        return Daemon(None);
    }
    let bin = std::env::var("RDSPAN_PCSCD").unwrap_or_else(|_| "pcscd".into());
    // Containers have no polkit agent, which pcscd would answer with a security violation.
    let args = std::env::var("RDSPAN_PCSCD_ARGS")
        .unwrap_or_else(|_| "--foreground --disable-polkit".into());
    let child = Command::new(bin)
        .args(args.split_whitespace())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start pcscd");
    println!("started pcscd (pid {})", child.id());
    let d = Daemon(Some(child));
    let end = Instant::now() + Duration::from_secs(10);
    while !reachable() {
        assert!(Instant::now() < end, "pcscd did not come up");
        std::thread::sleep(Duration::from_millis(100));
    }
    d
}

fn request(id: u32, ioctl: ScardIoCtlCode) -> DeviceControlRequest<ScardIoCtlCode> {
    DeviceControlRequest {
        header: DeviceIoRequest {
            device_id: 1,
            file_id: 0,
            completion_id: id,
            major_function: MajorFunction::DeviceControl,
            minor_function: MinorFunction::from(0),
        },
        output_buffer_length: 65_536,
        input_buffer_length: 0,
        io_control_code: ioctl,
    }
}

/// (io status, RPCE payload)
fn parts(resp: DeviceControlResponse) -> (u32, Vec<u8>) {
    let b = encode_vec(&RdpdrPdu::DeviceControlResponse(resp)).expect("encode");
    let status = u32::from_le_bytes(b[12..16].try_into().expect("status"));
    let len = u32::from_le_bytes(b[16..20].try_into().expect("len")) as usize;
    let payload = if len >= 16 {
        b[36..20 + len].to_vec()
    } else {
        Vec::new()
    };
    (status, payload)
}

fn rc(p: &[u8]) -> u32 {
    u32::from_le_bytes(p[0..4].try_into().expect("rc"))
}

fn wait_one(be: &mut ScardBackend) -> DeviceControlResponse {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let mut v = be.poll();
        if let Some(r) = v.pop() {
            return r;
        }
        assert!(Instant::now() < end, "no completion");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn pnp_state(current: u32) -> ReaderState {
    ReaderState {
        reader: PNP_READER.into(),
        common: ReaderStateCommonCall {
            current_state: CardStateFlags::from_bits_retain(current),
            event_state: CardStateFlags::from_bits_retain(0),
            atr_length: 0,
            atr: [0; 36],
        },
    }
}

fn gsc(ctx: ScardContext, timeout: u32, current: u32) -> ScardCall {
    ScardCall::GetStatusChangeCall(GetStatusChangeCall {
        context: ctx,
        timeout,
        states_ptr_length: 1,
        states_ptr: 1,
        states_length: 1,
        states: vec![pnp_state(current)],
    })
}

#[test]
fn live_pcscd_without_readers() {
    if !enabled() {
        eprintln!("skipped: set RDSPAN_TEST_PCSC=1");
        return;
    }
    let _daemon = ensure_daemon();

    // 1. The PC/SC layer on its own.
    let api = RealPcsc::new();
    let ctx = api.establish(Scope::System).expect("EstablishContext");
    api.is_valid(ctx).expect("IsValidContext");
    let readers = api.list_readers(ctx);
    println!("ListReaders -> {readers:?}");
    match &readers {
        Err(ReturnCode::NoReadersAvailable) => {}
        Ok(r) => assert!(!r.is_empty()),
        Err(e) => panic!("unexpected ListReaders error {e:?}"),
    }
    let cancel = AtomicBool::new(false);
    let q = [ReaderQuery {
        name: PNP_READER.into(),
        current_state: 0,
    }];
    let first = api
        .get_status_change(ctx, Some(Duration::from_secs(2)), &q, &cancel)
        .expect("PnP status with UNAWARE returns at once");
    println!("PnP first poll -> event_state {:#x}", first[0].event_state);
    api.release(ctx).expect("ReleaseContext");

    // 2. The same through the MS-RDPESC backend with real PDUs.
    let mut be = ScardBackend::new(Arc::new(RealPcsc::new()), Arc::new(|| {}));
    let out = be.handle_call(
        request(1, ScardIoCtlCode::EstablishContext),
        ScardCall::EstablishContextCall(EstablishContextCall {
            scope: Scope::System,
        }),
    );
    let (status, p) = parts(out.into_iter().next().expect("response"));
    assert_eq!((status, rc(&p)), (0, 0));
    let sctx = ScardContext::from_opaque(&p[16..24]).expect("context");

    let out = be.handle_call(
        request(2, ScardIoCtlCode::ListReadersW),
        ScardCall::ListReadersCall(ListReadersCall {
            context: sctx,
            groups_ptr_length: 0,
            groups_length: 0,
            groups_ptr: 0,
            groups: Vec::new(),
            readers_is_null: false,
            readers_size: 0xFFFF_FFFF,
        }),
    );
    assert!(out.is_empty(), "ListReaders runs on a worker");
    let (status, p) = parts(wait_one(&mut be));
    println!(
        "ListReadersW -> io status {status:#x}, return code {:#010x}",
        rc(&p)
    );
    assert_eq!(status, 0);
    assert!(
        rc(&p) == 0x8010_002E || rc(&p) == 0,
        "SCARD_E_NO_READERS_AVAILABLE expected"
    );

    // PnP: first poll answers at once, second parks until cancelled.
    assert!(
        be.handle_call(
            request(3, ScardIoCtlCode::GetStatusChangeW),
            gsc(sctx, 2000, 0)
        )
        .is_empty()
    );
    let (_, p) = parts(wait_one(&mut be));
    assert_eq!(rc(&p), 0);
    let ev = u32::from_le_bytes(p[20..24].try_into().expect("event"));
    println!("GetStatusChangeW(PnP) -> event_state {ev:#x}");
    assert!(
        be.handle_call(
            request(4, ScardIoCtlCode::GetStatusChangeW),
            gsc(sctx, 0xFFFF_FFFF, ev & !2),
        )
        .is_empty()
    );
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        be.poll().is_empty(),
        "no reader change, GetStatusChange stays parked"
    );
    let t0 = Instant::now();
    let out = be.handle_call(
        request(5, ScardIoCtlCode::Cancel),
        ScardCall::ContextCall(ContextCall { context: sctx }),
    );
    let (_, p) = parts(out.into_iter().next().expect("cancel response"));
    assert_eq!(rc(&p), 0);
    let (status, p) = parts(wait_one(&mut be));
    println!(
        "Cancel unblocked the parked GetStatusChange after {:?}: io {status:#x}, return code {:#010x}",
        t0.elapsed(),
        rc(&p)
    );
    assert_eq!((status, rc(&p)), (0, 0x8010_0002), "SCARD_E_CANCELLED");

    // A 300 ms status change on a quiet system times out.
    let (_, p) = {
        assert!(
            be.handle_call(
                request(6, ScardIoCtlCode::GetStatusChangeW),
                gsc(sctx, 300, ev & !2),
            )
            .is_empty()
        );
        parts(wait_one(&mut be))
    };
    println!("GetStatusChangeW(300 ms) -> return code {:#010x}", rc(&p));
    assert_eq!(rc(&p), 0x8010_000A, "SCARD_E_TIMEOUT");

    let out = be.handle_call(
        request(7, ScardIoCtlCode::ReleaseContext),
        ScardCall::ContextCall(ContextCall { context: sctx }),
    );
    assert!(out.is_empty());
    let (_, p) = parts(wait_one(&mut be));
    assert_eq!(rc(&p), 0);
    println!("live pcscd checks passed");
}
