//! Tests for the serial backend. A pseudo terminal pair plays the serial device: the slave
//! path is what the backend opens, the master is the "wire" the test reads and writes.
//! Requests are built as real MS-RDPEFS wire bytes and decoded with the IronRDP decoder;
//! responses are encoded to bytes and inspected there.

use std::sync::atomic::AtomicU32;
use std::time::{Duration, Instant};

use ironrdp_core::ReadCursor;
use ironrdp_rdpdr::pdu::efs::DeviceIoRequest;

use super::*;

/// Upper limit when polling for worker threads to appear or exit.
const THREAD_WAIT: Duration = Duration::from_secs(5);
const DEV: u32 = 0x0003_0000;
static NEXT: AtomicU32 = AtomicU32::new(1);

const SUCCESS: u32 = 0;
const TIMEOUT: u32 = 0x102;
const CANCELLED: u32 = 0xC000_0120;
const INVALID_PARAMETER: u32 = 0xC000_000D;
const NOT_SUPPORTED: u32 = 0xC000_00BB;
const INVALID_HANDLE: u32 = 0xC000_0008;
const SHARING: u32 = 0xC000_0043;
const NO_RESOURCES: u32 = 0xC000_009A;

const SET_BAUD: u32 = 0x001B_0004;
const SET_LINE: u32 = 0x001B_000C;
const SET_TIMEOUTS: u32 = 0x001B_001C;
const GET_TIMEOUTS: u32 = 0x001B_0020;
const SET_DTR: u32 = 0x001B_0024;
const SET_WAIT_MASK: u32 = 0x001B_0044;
const WAIT_ON_MASK: u32 = 0x001B_0048;
const PURGE: u32 = 0x001B_004C;
const GET_BAUD: u32 = 0x001B_0050;
const GET_LINE: u32 = 0x001B_0054;
const GET_PROPS: u32 = 0x001B_0074;
const GET_COMMSTATUS: u32 = 0x001B_006C;
const GET_MODEMSTATUS: u32 = 0x001B_0068;
const XOFF_COUNTER: u32 = 0x001B_0070;
const PAR_QUERY: u32 = 0x0016_0004;
const SET_HANDFLOW: u32 = 0x001B_0064;
const GET_HANDFLOW: u32 = 0x001B_0060;

/// A decoded completion: the PDU after the 4-byte RDPDR header.
#[derive(Debug, Clone)]
struct Resp {
    completion: u32,
    status: u32,
    body: Vec<u8>,
}

impl Resp {
    fn u32_at(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.body[off..off + 4].try_into().expect("4 bytes"))
    }
    /// Read data / control output (both are length-prefixed).
    fn data(&self) -> &[u8] {
        let n = self.u32_at(0) as usize;
        &self.body[4..4 + n]
    }
}

fn parse(m: &SvcMessage) -> Resp {
    let b = m.encode_unframed_pdu().expect("encode response");
    assert!(b.len() >= 16, "short response {b:?}");
    Resp {
        completion: u32::from_le_bytes(b[8..12].try_into().expect("4")),
        status: u32::from_le_bytes(b[12..16].try_into().expect("4")),
        body: b[16..].to_vec(),
    }
}

struct Rig {
    be: SerialBackend,
    master: OwnedFd,
    slave_keep: OwnedFd,
    path: PathBuf,
    name: String,
    file: u32,
    cid: u32,
    notified: Arc<AtomicUsize>,
    /// Completions drained while waiting for another one.
    stash: Vec<Resp>,
}

fn open_pty() -> (OwnedFd, OwnedFd, PathBuf) {
    // SAFETY: standard pty setup; every descriptor is wrapped right away.
    unsafe {
        let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK);
        assert!(m >= 0, "posix_openpt");
        let m = OwnedFd::from_raw_fd(m);
        assert_eq!(libc::grantpt(m.as_raw_fd()), 0);
        assert_eq!(libc::unlockpt(m.as_raw_fd()), 0);
        let mut buf = [0 as libc::c_char; 128];
        assert_eq!(
            libc::ptsname_r(m.as_raw_fd(), buf.as_mut_ptr(), buf.len()),
            0
        );
        let path = PathBuf::from(
            std::ffi::CStr::from_ptr(buf.as_ptr())
                .to_str()
                .expect("utf8")
                .to_owned(),
        );
        let s = libc::open(buf.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
        assert!(s >= 0, "open slave");
        (m, OwnedFd::from_raw_fd(s), path)
    }
}

fn wire(dev: u32, file: u32, cid: u32, major: u32) -> Vec<u8> {
    let mut v = Vec::new();
    for x in [dev, file, cid, major, 0] {
        v.extend(x.to_le_bytes());
    }
    v
}

impl Rig {
    fn new() -> Self {
        let (master, slave_keep, path) = open_pty();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("P{n}");
        let notified = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&notified);
        let notify: Notify = Arc::new(move || {
            c.fetch_add(1, Ordering::Relaxed);
        });
        let be = SerialBackend::new(vec![(DEV, path.clone(), name.clone())], notify);
        Self {
            be,
            master,
            slave_keep,
            path,
            name,
            file: 0,
            cid: 100,
            notified,
            stash: Vec::new(),
        }
    }

    /// Decode wire bytes the way the SVC processor does, then hand them to the backend.
    fn submit(&mut self, body: &[u8], extra: Vec<u8>) -> Vec<Resp> {
        let mut bytes = body.to_vec();
        bytes.extend(extra);
        let mut src = ReadCursor::new(&bytes);
        let hdr = DeviceIoRequest::decode(&mut src).expect("header");
        let req = PortIoRequest::decode_or_unsupported(hdr, &mut src)
            .expect("decode")
            .expect("not rejected");
        assert!(src.is_empty(), "trailing bytes");
        self.be
            .handle(req)
            .expect("handle")
            .iter()
            .map(parse)
            .collect()
    }

    fn next_cid(&mut self) -> u32 {
        self.cid += 1;
        self.cid
    }

    fn create(&mut self) -> Resp {
        let cid = self.next_cid();
        let mut b = Vec::new();
        b.extend(0u32.to_le_bytes()); // access
        b.extend(0u64.to_le_bytes());
        for x in [0u32, 0, 1, 0, 0] {
            b.extend(x.to_le_bytes());
        }
        let r = self.submit(&wire(DEV, 0, cid, 0), b).remove(0);
        if r.status == SUCCESS {
            self.file = r.u32_at(0);
        }
        r
    }

    fn open(&mut self) {
        assert_eq!(self.create().status, SUCCESS);
    }

    fn close(&mut self) -> Vec<Resp> {
        let cid = self.next_cid();
        let f = self.file;
        self.submit(&wire(DEV, f, cid, 2), vec![0; 32])
    }

    /// Issue an IOCTL; returns its completion id and any immediate response.
    fn ioctl_raw(&mut self, code: u32, input: &[u8], out_len: u32) -> (u32, Vec<Resp>) {
        let cid = self.next_cid();
        let f = self.file;
        let mut b = Vec::new();
        b.extend(out_len.to_le_bytes());
        b.extend(u32::try_from(input.len()).expect("len").to_le_bytes());
        b.extend(code.to_le_bytes());
        b.extend([0u8; 20]);
        b.extend(input);
        (cid, self.submit(&wire(DEV, f, cid, 0x0E), b))
    }

    /// IOCTL that must answer immediately.
    fn ioctl(&mut self, code: u32, input: &[u8], out_len: u32) -> Resp {
        let (_, mut r) = self.ioctl_raw(code, input, out_len);
        assert_eq!(r.len(), 1, "expected an immediate answer for {code:#x}");
        r.remove(0)
    }

    fn read_raw(&mut self, len: u32) -> (u32, Vec<Resp>) {
        let cid = self.next_cid();
        let f = self.file;
        let mut b = Vec::new();
        b.extend(len.to_le_bytes());
        b.extend(0u64.to_le_bytes());
        b.extend([0u8; 20]);
        (cid, self.submit(&wire(DEV, f, cid, 3), b))
    }

    fn write_raw(&mut self, data: &[u8]) -> (u32, Vec<Resp>) {
        let cid = self.next_cid();
        let f = self.file;
        let mut b = Vec::new();
        b.extend(u32::try_from(data.len()).expect("len").to_le_bytes());
        b.extend(0u64.to_le_bytes());
        b.extend([0u8; 20]);
        b.extend(data);
        (cid, self.submit(&wire(DEV, f, cid, 4), b))
    }

    fn flush_raw(&mut self) -> (u32, Vec<Resp>) {
        let cid = self.next_cid();
        let f = self.file;
        (cid, self.submit(&wire(DEV, f, cid, 9), Vec::new()))
    }

    fn timeouts(&mut self, t: [u32; 5]) {
        let input: Vec<u8> = t.iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(self.ioctl(SET_TIMEOUTS, &input, 0).status, SUCCESS);
    }

    /// Wait for the deferred completion of `cid`.
    fn await_cid(&mut self, cid: u32) -> Resp {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            for m in self.be.poll_deferred() {
                self.stash.push(parse(&m));
            }
            if let Some(i) = self.stash.iter().position(|r| r.completion == cid) {
                return self.stash.remove(i);
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for completion {cid}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn assert_pending(&mut self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
        self.stash.extend(self.be.poll_deferred().iter().map(parse));
        assert!(
            self.stash.is_empty(),
            "unexpected completion {:?}",
            self.stash
        );
    }

    fn master_write(&self, data: &[u8]) {
        // SAFETY: valid buffer.
        let n = unsafe { libc::write(self.master.as_raw_fd(), data.as_ptr().cast(), data.len()) };
        assert_eq!(usize::try_from(n).ok(), Some(data.len()));
    }

    fn master_read(&self, want: usize) -> Vec<u8> {
        let end = Instant::now() + Duration::from_secs(3);
        let mut out = Vec::new();
        while out.len() < want {
            let mut buf = [0u8; 256];
            // SAFETY: valid buffer.
            let n = unsafe { libc::read(self.master.as_raw_fd(), buf.as_mut_ptr().cast(), 256) };
            if n > 0 {
                out.extend_from_slice(&buf[..n.unsigned_abs()]);
            } else {
                assert!(Instant::now() < end, "master read timed out, got {out:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        out
    }

    fn slave_termios(&self) -> libc::termios {
        get_termios(self.slave_keep.as_raw_fd()).expect("tcgetattr")
    }

    /// Poll /proc/self/task every 10 ms until this rig has `expected` worker threads or
    /// `deadline` passes; returns the last count (a fresh thread sets its name a moment
    /// after spawn, and a joined one may take a moment to leave the task list).
    fn wait_worker_threads(&self, expected: usize, deadline: Duration) -> usize {
        let end = Instant::now() + deadline;
        loop {
            let n = self.count_threads();
            if n == expected || Instant::now() >= end {
                return n;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn count_threads(&self) -> usize {
        let want = format!("serial-{}", self.name.to_ascii_lowercase());
        std::fs::read_dir("/proc/self/task")
            .expect("task dir")
            .flatten()
            .filter(|e| {
                std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == want)
            })
            .count()
    }
}

fn le(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

// ---- discovery -----------------------------------------------------------------

fn tmp(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rdspan-serial-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("mkdir");
    p
}

#[test]
fn discovery_names_and_filters() {
    let root = tmp("disc");
    let (dev, sys) = (root.join("dev"), root.join("sys"));
    std::fs::create_dir_all(&dev).expect("dev");
    for n in [
        "ttyS0", "ttyS1", "ttyS2", "ttyS3", "ttyUSB1", "ttyUSB0", "ttyACM0", "tty0", "ttyUSBx",
        "null",
    ] {
        std::fs::write(dev.join(n), b"").expect("node");
    }
    // ttyS0 and ttyS2 are real UARTs, ttyS1 is a placeholder, ttyS3 has no attribute and
    // is a regular file (open succeeds, TIOCGSERIAL fails) so it is dropped too.
    for (n, t) in [("ttyS0", "4"), ("ttyS1", "0"), ("ttyS2", "4")] {
        std::fs::create_dir_all(sys.join(n)).expect("sys");
        std::fs::write(sys.join(n).join("type"), format!("{t}\n")).expect("type");
    }
    let got = discover_in(&dev, &sys);
    let names: Vec<(String, String)> = got
        .iter()
        .map(|p| {
            (
                p.path
                    .file_name()
                    .expect("name")
                    .to_string_lossy()
                    .into_owned(),
                p.name.clone(),
            )
        })
        .collect();
    let want = [
        ("ttyS0", "COM1"),
        ("ttyS2", "COM3"),
        ("ttyUSB0", "COM2"),
        ("ttyUSB1", "COM4"),
        ("ttyACM0", "COM5"),
    ]
    .map(|(a, b)| (a.to_owned(), b.to_owned()));
    assert_eq!(names, want);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn discovery_limit_and_no_dev() {
    let root = tmp("lim");
    for i in 0..30 {
        std::fs::write(root.join(format!("ttyUSB{i}")), b"").expect("node");
    }
    let got = discover_in(&root, &root.join("nosys"));
    assert_eq!(got.len(), MAX_PORTS);
    assert_eq!(got[0].name, "COM1");
    assert!(discover_in(&root.join("missing"), &root).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn override_list_parsing() {
    let got = parse_override_with(
        "/dev/ttyUSB0=COM3; /dev/ttyS1 = com1 ,rel/path=COM9;/dev/x=bad:name;/dev/ttyUSB0=COM4;/dev/y=COM3;junk;/dev/z=;/dev/../etc/passwd=COM5",
        &|_| true,
    );
    assert_eq!(
        got,
        vec![
            PortSpec {
                path: "/dev/ttyUSB0".into(),
                name: "COM3".into()
            },
            PortSpec {
                path: "/dev/ttyS1".into(),
                name: "COM1".into()
            },
        ]
    );
    assert!(discover(Some("")).is_empty());
}

#[test]
fn override_requires_existing_character_devices() {
    let root = tmp("ovr");
    let file = root.join("regular");
    std::fs::write(&file, b"").expect("file");
    let link = root.join("link");
    std::os::unix::fs::symlink("/dev/null", &link).expect("symlink");
    let text = format!(
        "/dev/null=COM1;{}=COM2;{}=COM3;/nonexistent/tty=COM4",
        file.display(),
        link.display()
    );
    let got = parse_override(&text);
    let names: Vec<&str> = got.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        ["COM1", "COM3"],
        "regular files and missing nodes are dropped"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn huge_tty_numbers_do_not_overflow() {
    let got = assign_names(
        &[(u32::MAX, PathBuf::from("/dev/ttyS4294967295"))],
        Vec::new(),
    );
    assert_eq!(got.len(), 1);
}

#[test]
fn errno_mapping() {
    assert_eq!(status_from_errno(libc::EACCES), NtStatus::ACCESS_DENIED);
    assert_eq!(status_from_errno(libc::EBUSY), NtStatus::SHARING_VIOLATION);
    assert_eq!(status_from_errno(libc::ENOENT), NtStatus::NO_SUCH_FILE);
    assert_eq!(status_from_errno(libc::EINVAL), NtStatus::INVALID_PARAMETER);
    assert_eq!(status_from_errno(libc::ENOTTY), NtStatus::NOT_SUPPORTED);
    assert_eq!(u32::from(status_from_errno(libc::EIO)), 0xC000_0185);
    assert_eq!(u32::from(status_from_errno(libc::EXDEV)), 0xC000_0001);
}

// ---- create / close ---------------------------------------------------------------

#[test]
fn create_sets_raw_mode_and_close_restores() {
    let mut r = Rig::new();
    let before = r.slave_termios();
    assert!(
        before.c_lflag & libc::ICANON != 0,
        "a fresh pty is canonical"
    );
    r.open();
    assert!(r.file != 0);
    let t = r.slave_termios();
    assert_eq!(
        t.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG),
        0,
        "raw mode"
    );
    assert!(t.c_cflag & libc::CLOCAL != 0 && t.c_cflag & libc::CREAD != 0);
    assert_eq!(r.wait_worker_threads(1, THREAD_WAIT), 1);
    let cl = r.close();
    assert_eq!(cl.len(), 1);
    assert_eq!(cl[0].status, SUCCESS);
    assert_eq!(
        r.wait_worker_threads(0, THREAD_WAIT),
        0,
        "close joins the worker"
    );
    assert_eq!(
        r.slave_termios().c_lflag,
        before.c_lflag,
        "settings restored"
    );
}

#[test]
fn second_create_wrong_file_and_unknown_device() {
    let mut r = Rig::new();
    r.open();
    assert_eq!(r.create().status, SHARING);
    let real = r.file;
    r.file = real + 7;
    assert_eq!(r.ioctl(GET_BAUD, &[], 4).status, INVALID_HANDLE);
    let (_, imm) = r.read_raw(4);
    assert_eq!(imm[0].status, INVALID_HANDLE);
    assert_eq!(r.close()[0].status, INVALID_HANDLE);
    r.file = real;
    assert_eq!(r.close()[0].status, SUCCESS);
    // After close the file id is stale.
    assert_eq!(r.ioctl(GET_BAUD, &[], 4).status, INVALID_HANDLE);
    // Open again works.
    r.open();
    r.close();
}

#[test]
fn create_fails_for_missing_and_non_tty() {
    let notify: Notify = Arc::new(|| {});
    let mut be = SerialBackend::new(
        vec![
            (1, PathBuf::from("/nonexistent/ttyX"), "COM1".into()),
            (2, PathBuf::from("/dev/null"), "COM2".into()),
        ],
        notify,
    );
    let mut cid = 0;
    for (dev, want) in [(1u32, 0xC000_000Fu32), (2, NOT_SUPPORTED)] {
        cid += 1;
        let mut b = wire(dev, 0, cid, 0);
        b.extend(0u32.to_le_bytes());
        b.extend(0u64.to_le_bytes());
        for x in [0u32, 0, 1, 0, 0] {
            b.extend(x.to_le_bytes());
        }
        let mut src = ReadCursor::new(&b);
        let hdr = DeviceIoRequest::decode(&mut src).expect("hdr");
        let req = PortIoRequest::decode_or_unsupported(hdr, &mut src)
            .expect("decode")
            .expect("ok");
        let out = be.handle(req).expect("handle");
        assert_eq!(parse(&out[0]).status, want, "device {dev}");
        assert!(!be.is_open(dev));
    }
}

// ---- configuration IOCTLs ---------------------------------------------------------------

#[test]
fn baud_and_line_control_reach_termios() {
    let mut r = Rig::new();
    r.open();
    assert_eq!(r.ioctl(SET_BAUD, &le(&[19200]), 0).status, SUCCESS);
    let t = r.slave_termios();
    // SAFETY: valid termios.
    assert_eq!(unsafe { libc::cfgetospeed(&raw const t) }, libc::B19200);
    assert_eq!(r.ioctl(GET_BAUD, &[], 4).data().len(), 4);
    let g = r.ioctl(GET_BAUD, &[], 4);
    assert_eq!(g.u32_at(0), 4);
    assert_eq!(u32::from_le_bytes(g.data().try_into().expect("4")), 19200);
    assert_eq!(r.ioctl(SET_BAUD, &le(&[0]), 0).status, INVALID_PARAMETER);
    assert_eq!(r.ioctl(SET_BAUD, &le(&[19200]), 0).status, SUCCESS);
    assert_eq!(
        r.ioctl(SET_BAUD, &[1, 2], 0).status,
        0xC000_0023,
        "short input"
    );

    // 2 stop bits, odd parity, 7 data bits. A pty forces CS8 and no parity (the kernel
    // pty driver clears them), so only the stop bit and INPCK are visible here; the
    // data bit / parity mapping is checked on a plain termios in `line_control_mapping`.
    assert_eq!(r.ioctl(SET_LINE, &[2, 1, 7], 0).status, SUCCESS);
    let t = r.slave_termios();
    assert!(t.c_cflag & libc::CSTOPB != 0);
    assert!(t.c_iflag & libc::INPCK != 0);
    assert_eq!(r.ioctl(GET_LINE, &[], 3).data()[0], 2);
    assert_eq!(r.ioctl(SET_LINE, &[0, 0, 8], 0).status, SUCCESS);
    let t = r.slave_termios();
    assert_eq!(t.c_cflag & libc::CSTOPB, 0);
    assert_eq!(t.c_iflag & libc::INPCK, 0);
    for bad in [[0u8, 0, 4], [1, 0, 8], [0, 9, 8], [3, 0, 8]] {
        assert_eq!(
            r.ioctl(SET_LINE, &bad, 0).status,
            INVALID_PARAMETER,
            "{bad:?}"
        );
    }
    r.close();
}

#[test]
fn line_control_mapping() {
    // SAFETY: an all-zero termios is valid plain data.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    for word in 5..=8u8 {
        for parity in 0..=4u8 {
            for stop in [0u8, 1, 2] {
                let ok = (stop != 1 || word == 5) && (stop != 2 || word != 5);
                let r = set_line_control(&mut t, [stop, parity, word]);
                assert_eq!(r.is_ok(), ok, "{stop} {parity} {word}");
                if ok {
                    assert_eq!(line_control(&t, stop), [stop, parity, word]);
                }
            }
        }
    }
    assert!(set_line_control(&mut t, [0, 5, 8]).is_err());
    assert!(set_line_control(&mut t, [0, 0, 9]).is_err());
    set_line_control(&mut t, [2, 1, 7]).expect("7O2");
    assert_eq!(t.c_cflag & libc::CSIZE, libc::CS7);
    assert!(
        t.c_cflag & (libc::PARENB | libc::PARODD | libc::CSTOPB)
            == (libc::PARENB | libc::PARODD | libc::CSTOPB)
    );
}

#[test]
fn handflow_maps_flow_control() {
    let mut r = Rig::new();
    r.open();
    // CTS handshake + auto transmit/receive.
    assert_eq!(
        r.ioctl(SET_HANDFLOW, &le(&[0x09, 0x03, 100, 200]), 0)
            .status,
        SUCCESS
    );
    let t = r.slave_termios();
    assert!(t.c_cflag & libc::CRTSCTS != 0);
    assert!(t.c_iflag & libc::IXON != 0 && t.c_iflag & libc::IXOFF != 0);
    let g = r.ioctl(GET_HANDFLOW, &[], 16);
    assert_eq!(g.data(), le(&[0x09, 0x03, 100, 200]).as_slice());
    assert_eq!(r.ioctl(SET_HANDFLOW, &le(&[0, 0, 0, 0]), 0).status, SUCCESS);
    let t = r.slave_termios();
    assert_eq!(t.c_cflag & libc::CRTSCTS, 0);
    assert_eq!(t.c_iflag & (libc::IXON | libc::IXOFF), 0);
    assert_eq!(
        r.ioctl(SET_HANDFLOW, &le(&[3, 0, 0, 0]), 0).status,
        INVALID_PARAMETER
    );
    r.close();
}

#[test]
fn timeouts_roundtrip_and_validation() {
    let mut r = Rig::new();
    r.open();
    let g = r.ioctl(GET_TIMEOUTS, &[], 20);
    assert_eq!(
        g.data(),
        le(&[200, 0, 5000, 0, 60_000]).as_slice(),
        "mstsc defaults"
    );
    r.timeouts([1, 2, 3, 4, 5]);
    assert_eq!(
        r.ioctl(GET_TIMEOUTS, &[], 20).data(),
        le(&[1, 2, 3, 4, 5]).as_slice()
    );
    assert_eq!(
        r.ioctl(SET_TIMEOUTS, &le(&[u32::MAX, u32::MAX, u32::MAX, 0, 0]), 0)
            .status,
        INVALID_PARAMETER
    );
    assert_eq!(r.ioctl(SET_TIMEOUTS, &le(&[1, 2]), 0).status, 0xC000_0023);
    r.close();
}

#[test]
fn status_properties_modem_and_unsupported() {
    let mut r = Rig::new();
    r.open();
    let p = r.ioctl(GET_PROPS, &[], 64);
    assert_eq!(p.data().len(), 64);
    assert_eq!(u16::from_le_bytes([p.data()[0], p.data()[1]]), 64);
    assert_eq!(r.ioctl(GET_PROPS, &[], 8).status, 0xC000_0023);
    let c = r.ioctl(GET_COMMSTATUS, &[], 20);
    assert_eq!(c.status, SUCCESS);
    assert_eq!(c.u32_at(0), 20, "SERIAL_STATUS is 20 bytes");
    r.master_write(b"abc");
    std::thread::sleep(Duration::from_millis(30));
    let c = r.ioctl(GET_COMMSTATUS, &[], 20);
    assert_eq!(
        u32::from_le_bytes(c.data()[8..12].try_into().expect("4")),
        3,
        "bytes in the input queue"
    );
    // A pty has no modem lines: status reads as zero, DTR/RTS changes are accepted.
    assert_eq!(r.ioctl(GET_MODEMSTATUS, &[], 4).data(), &[0, 0, 0, 0]);
    assert_eq!(r.ioctl(SET_DTR, &[], 0).status, SUCCESS);
    assert_eq!(r.ioctl(0x001B_0034, &[], 0).status, SUCCESS, "CLR_RTS");
    assert_eq!(r.ioctl(0x001B_0014, &[], 0).status, SUCCESS, "BREAK_OFF");
    assert_eq!(r.ioctl(0x001B_0008, &le(&[4096, 4096]), 0).status, SUCCESS);
    assert_eq!(
        r.ioctl(0x001B_0058, &[0, 0, 0, 0, 0x11, 0x13], 0).status,
        SUCCESS,
        "SET_CHARS"
    );
    assert_eq!(
        r.ioctl(0x001B_005C, &[], 6).data(),
        &[0, 0, 0, 0, 0x11, 0x13]
    );
    assert_eq!(r.ioctl(0x001B_008C, &[], 24).data().len(), 24, "GET_STATS");
    // Unsupported ones are answered, never dropped.
    assert_eq!(r.ioctl(XOFF_COUNTER, &le(&[1, 2]), 0).status, NOT_SUPPORTED);
    assert_eq!(r.ioctl(PAR_QUERY, &[], 4).status, NOT_SUPPORTED);
    assert_eq!(r.ioctl(0x00FF_FFFC, &[], 0).status, NOT_SUPPORTED);
    r.close();
}

// ---- data path ---------------------------------------------------------------

#[test]
fn write_reaches_the_device_and_read_returns_device_data() {
    let mut r = Rig::new();
    r.open();
    r.timeouts([0, 0, 500, 0, 0]); // total timeout 500 ms: whatever arrives
    let (cid, imm) = r.write_raw(b"hello serial");
    let w = if imm.is_empty() {
        r.await_cid(cid)
    } else {
        imm[0].clone()
    };
    assert_eq!(w.status, SUCCESS);
    assert_eq!(w.u32_at(0), 12, "all bytes written");
    assert_eq!(r.master_read(12), b"hello serial");

    // Read with the request fully satisfied.
    r.master_write(b"world");
    let (cid, imm) = r.read_raw(5);
    let rd = if imm.is_empty() {
        r.await_cid(cid)
    } else {
        imm[0].clone()
    };
    assert_eq!(rd.status, SUCCESS);
    assert_eq!(rd.data(), b"world");

    // A pending read completes when the data arrives.
    r.timeouts([0; 5]);
    let (cid, imm) = r.read_raw(4);
    assert!(imm.is_empty(), "no data: the read stays pending");
    r.assert_pending(40);
    r.master_write(b"ab");
    r.assert_pending(60); // still waiting for 2 more bytes (no timeouts set)
    r.master_write(b"cd");
    let rd = r.await_cid(cid);
    assert_eq!((rd.status, rd.data()), (SUCCESS, &b"abcd"[..]));
    assert!(
        r.notified.load(Ordering::Relaxed) > 0,
        "notify callback ran"
    );

    // Stats count bytes.
    let s = r.ioctl(0x001B_008C, &[], 24);
    assert_eq!(u32::from_le_bytes(s.data()[0..4].try_into().expect("4")), 9);
    assert_eq!(
        u32::from_le_bytes(s.data()[4..8].try_into().expect("4")),
        12
    );
    r.close();
}

#[test]
fn write_larger_than_the_pty_buffer_completes_in_pieces() {
    let mut r = Rig::new();
    r.open();
    let data: Vec<u8> = (0..300_000u32)
        .map(|i| u8::try_from(i % 251).expect("u8"))
        .collect();
    let (cid, imm) = r.write_raw(&data);
    assert!(imm.is_empty(), "does not fit: stays pending until drained");
    let mut got = Vec::new();
    let end = Instant::now() + Duration::from_secs(10);
    while got.len() < data.len() {
        let mut buf = [0u8; 8192];
        // SAFETY: valid buffer.
        let n = unsafe { libc::read(r.master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            got.extend_from_slice(&buf[..n.unsigned_abs()]);
        } else {
            assert!(Instant::now() < end, "drain timed out at {}", got.len());
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(got, data);
    let w = r.await_cid(cid);
    assert_eq!((w.status, w.u32_at(0)), (SUCCESS, 300_000));
    r.close();
}

#[test]
fn read_timeouts_follow_windows_semantics() {
    let mut r = Rig::new();
    r.open();

    // Immediate return: MAXULONG, 0, 0.
    r.timeouts([u32::MAX, 0, 0, 0, 0]);
    let (cid, imm) = r.read_raw(8);
    let x = if imm.is_empty() {
        r.await_cid(cid)
    } else {
        imm[0].clone()
    };
    assert_eq!(
        (x.status, x.data().len()),
        (SUCCESS, 0),
        "immediate mode succeeds even with nothing buffered"
    );
    // No wall-clock bound: with MAXULONG/0/0 and nothing buffered, the alternative to an
    // immediate return is waiting indefinitely, and `await_cid` already fails after 5 s,
    // so a successful completion proves the read did not wait.
    r.master_write(b"xy");
    std::thread::sleep(Duration::from_millis(20));
    let (cid, imm) = r.read_raw(8);
    let x = if imm.is_empty() {
        r.await_cid(cid)
    } else {
        imm[0].clone()
    };
    assert_eq!((x.status, x.data()), (SUCCESS, &b"xy"[..]));

    // Total timeout (constant 150 ms, nothing arrives): STATUS_TIMEOUT after the delay.
    r.timeouts([0, 0, 150, 0, 0]);
    let t0 = Instant::now();
    let (cid, imm) = r.read_raw(8);
    assert!(imm.is_empty());
    let x = r.await_cid(cid);
    let dt = t0.elapsed();
    assert_eq!((x.status, x.data().len()), (TIMEOUT, 0));
    // Lower bound only (nominal 150 ms, 50 ms slack): the timer must not fire early.
    // "Did not hang" is proven by `await_cid`'s 5 s deadline, so no upper bound.
    assert!(dt >= Duration::from_millis(100), "{dt:?}");

    // Multiplier: 40 ms per requested byte, 2 bytes asked: 80 ms.
    r.timeouts([0, 40, 0, 0, 0]);
    let t0 = Instant::now();
    let (cid, _) = r.read_raw(2);
    let x = r.await_cid(cid);
    assert_eq!(x.status, TIMEOUT);
    // Lower bound only (nominal 80 ms, 50 ms slack: 30 ms): 2 bytes * 40 ms, not the
    // 0 ms a missing multiplier would give.
    assert!(t0.elapsed() >= Duration::from_millis(30));

    // Partial data at timer expiry is STATUS_TIMEOUT with the bytes (serial.sys).
    r.timeouts([0, 0, 200, 0, 0]);
    let (cid, _) = r.read_raw(10);
    r.master_write(b"abc");
    let x = r.await_cid(cid);
    assert_eq!((x.status, x.data()), (TIMEOUT, &b"abc"[..]));

    // Interval timeout: complete 80 ms after the last byte, long before the total.
    r.timeouts([80, 0, 5000, 0, 0]);
    let t0 = Instant::now();
    let (cid, _) = r.read_raw(10);
    r.assert_pending(100);
    r.master_write(b"q");
    let x = r.await_cid(cid);
    assert_eq!((x.status, x.data()), (TIMEOUT, &b"q"[..]));
    // The 80 ms interval timer ended the read, not the 5 s total: finishing in under
    // half of the total (2.5 s) distinguishes them with a wide margin for a loaded runner.
    assert!(t0.elapsed() < Duration::from_millis(2500));

    // MAXULONG, MAXULONG, 100: first byte (or the constant), no waiting for the rest.
    r.timeouts([u32::MAX, u32::MAX, 100, 0, 0]);
    let (cid, _) = r.read_raw(10);
    r.assert_pending(20);
    r.master_write(b"z");
    let x = r.await_cid(cid);
    assert_eq!((x.status, x.data()), (SUCCESS, &b"z"[..]));
    let (cid, _) = r.read_raw(10);
    assert_eq!(r.await_cid(cid).status, TIMEOUT);
    r.close();
}

#[test]
fn queued_reads_complete_in_order_and_zero_length_is_immediate() {
    let mut r = Rig::new();
    r.open();
    let (c0, imm) = r.read_raw(0);
    let z = if imm.is_empty() {
        r.await_cid(c0)
    } else {
        imm[0].clone()
    };
    assert_eq!((z.status, z.data().len()), (SUCCESS, 0));
    r.timeouts([0, 0, 2000, 0, 0]);
    let (a, _) = r.read_raw(2);
    let (b, _) = r.read_raw(2);
    r.master_write(b"1234");
    let mut seen = Vec::new();
    let end = Instant::now() + Duration::from_secs(5);
    while seen.len() < 2 {
        for m in r.be.poll_deferred() {
            seen.push(parse(&m));
        }
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!((seen[0].completion, seen[0].data()), (a, &b"12"[..]));
    assert_eq!((seen[1].completion, seen[1].data()), (b, &b"34"[..]));
    r.close();
}

#[test]
fn outstanding_requests_are_capped() {
    let mut r = Rig::new();
    r.open();
    for _ in 0..MAX_PENDING {
        let (_, imm) = r.read_raw(1);
        assert!(imm.is_empty());
    }
    let (_, imm) = r.read_raw(1);
    assert_eq!(imm[0].status, NO_RESOURCES);
    // Closing completes all of them as cancelled before the close response.
    let out = r.close();
    assert_eq!(out.len(), MAX_PENDING + 1);
    assert!(out[..MAX_PENDING].iter().all(|x| x.status == CANCELLED));
    assert_eq!(out[MAX_PENDING].status, SUCCESS);
    assert_eq!(r.wait_worker_threads(0, THREAD_WAIT), 0);
}

// ---- wait on mask, purge, flush ---------------------------------------------------------------

#[test]
fn wait_on_mask_fires_on_rx_and_handles_misuse() {
    let mut r = Rig::new();
    r.open();
    // No mask: invalid.
    assert_eq!(r.ioctl(WAIT_ON_MASK, &[], 4).status, INVALID_PARAMETER);
    assert_eq!(
        r.ioctl(SET_WAIT_MASK, &le(&[0x2000]), 0).status,
        INVALID_PARAMETER
    );
    let (cid, imm) = r.ioctl_raw(SET_WAIT_MASK, &le(&[0x1]), 0);
    let m = if imm.is_empty() {
        r.await_cid(cid)
    } else {
        imm[0].clone()
    };
    assert_eq!(m.status, SUCCESS);
    assert_eq!(
        r.ioctl(0x001B_0040, &[], 4).data(),
        le(&[1]).as_slice(),
        "GET_WAIT_MASK"
    );

    let (wait, imm) = r.ioctl_raw(WAIT_ON_MASK, &[], 4);
    assert!(imm.is_empty(), "waits for the event");
    // A second wait is refused.
    let (w2, imm2) = r.ioctl_raw(WAIT_ON_MASK, &[], 4);
    let second = if imm2.is_empty() {
        r.await_cid(w2)
    } else {
        imm2[0].clone()
    };
    assert_eq!(second.status, INVALID_PARAMETER);
    r.assert_pending(60);
    r.master_write(b"!");
    let ev = r.await_cid(wait);
    assert_eq!(ev.status, SUCCESS);
    assert_eq!(ev.data(), le(&[1]).as_slice(), "SERIAL_EV_RXCHAR");

    // Changing the mask completes a pending wait with no events.
    let (wait, _) = r.ioctl_raw(WAIT_ON_MASK, &[], 4);
    // The byte above is still unread but already reported; this wait must block.
    r.assert_pending(60);
    let (cid, _) = r.ioctl_raw(SET_WAIT_MASK, &le(&[0x1]), 0);
    let w = r.await_cid(wait);
    assert_eq!((w.status, w.data()), (SUCCESS, &le(&[0])[..]));
    let m = r.await_cid(cid);
    assert_eq!(m.status, SUCCESS);
    r.close();
}

#[test]
fn rx_event_is_latched_between_waits() {
    let mut r = Rig::new();
    r.open();
    let (cid, imm) = r.ioctl_raw(SET_WAIT_MASK, &le(&[0x1]), 0);
    if imm.is_empty() {
        r.await_cid(cid);
    }
    r.master_write(b"x");
    std::thread::sleep(Duration::from_millis(80)); // no wait pending: the event is kept
    let (wait, imm) = r.ioctl_raw(WAIT_ON_MASK, &[], 4);
    let ev = if imm.is_empty() {
        r.await_cid(wait)
    } else {
        imm[0].clone()
    };
    assert_eq!(ev.data(), le(&[1]).as_slice());
    r.close();
}

#[test]
fn txempty_event_after_write_drains() {
    let mut r = Rig::new();
    r.open();
    let (cid, imm) = r.ioctl_raw(SET_WAIT_MASK, &le(&[0x4]), 0);
    if imm.is_empty() {
        r.await_cid(cid);
    }
    let (wait, _) = r.ioctl_raw(WAIT_ON_MASK, &[], 4);
    let (wcid, imm) = r.write_raw(b"data");
    if imm.is_empty() {
        let _ = r.await_cid(wcid);
    }
    assert_eq!(r.master_read(4), b"data");
    let ev = r.await_cid(wait);
    assert_eq!(ev.data(), le(&[4]).as_slice(), "SERIAL_EV_TXEMPTY");
    r.close();
}

#[test]
fn purge_clears_input_and_aborts_pending() {
    let mut r = Rig::new();
    r.open();
    r.master_write(b"stale");
    std::thread::sleep(Duration::from_millis(30));
    let (cid, imm) = r.ioctl_raw(PURGE, &le(&[0x08]), 0); // RXCLEAR
    let p = if imm.is_empty() {
        r.await_cid(cid)
    } else {
        imm[0].clone()
    };
    assert_eq!(p.status, SUCCESS);
    r.timeouts([u32::MAX, 0, 0, 0, 0]);
    let (cid, imm) = r.read_raw(16);
    let x = if imm.is_empty() {
        r.await_cid(cid)
    } else {
        imm[0].clone()
    };
    assert_eq!(
        (x.status, x.data().len()),
        (SUCCESS, 0),
        "the stale bytes are gone"
    );

    // RXABORT cancels a pending read.
    r.timeouts([0; 5]);
    let (rd, imm) = r.read_raw(16);
    assert!(imm.is_empty());
    let (pc, _) = r.ioctl_raw(PURGE, &le(&[0x02]), 0);
    let first = r.await_cid(rd);
    assert_eq!(first.status, CANCELLED);
    assert_eq!(r.await_cid(pc).status, SUCCESS);

    // TXABORT cancels a blocked write; TXCLEAR is accepted.
    let big = vec![7u8; 400_000];
    let (wr, imm) = r.write_raw(&big);
    assert!(imm.is_empty());
    let (pc, _) = r.ioctl_raw(PURGE, &le(&[0x05]), 0);
    let w = r.await_cid(wr);
    assert_eq!(w.status, CANCELLED);
    assert_eq!(r.await_cid(pc).status, SUCCESS);

    // Invalid flags.
    assert_eq!(r.ioctl(PURGE, &le(&[0]), 0).status, INVALID_PARAMETER);
    assert_eq!(r.ioctl(PURGE, &le(&[0x10]), 0).status, INVALID_PARAMETER);
    r.close();
}

#[test]
fn flush_waits_for_the_output_queue() {
    let mut r = Rig::new();
    r.open();
    let (wc, imm) = r.write_raw(b"flushme");
    if imm.is_empty() {
        r.await_cid(wc);
    }
    let (fc, imm) = r.flush_raw();
    if imm.is_empty() {
        // The pty keeps the bytes queued until the master reads them.
        assert_eq!(r.master_read(7), b"flushme");
        assert_eq!(r.await_cid(fc).status, SUCCESS);
    } else {
        assert_eq!(imm[0].status, SUCCESS);
    }
    r.close();
}

#[test]
fn close_stops_the_thread_and_cancels_a_wait() {
    let mut r = Rig::new();
    r.open();
    let (cid, imm) = r.ioctl_raw(SET_WAIT_MASK, &le(&[0x1]), 0);
    if imm.is_empty() {
        r.await_cid(cid);
    }
    let (_, _) = r.ioctl_raw(WAIT_ON_MASK, &[], 4);
    let (_, _) = r.read_raw(4);
    assert_eq!(r.wait_worker_threads(1, THREAD_WAIT), 1);
    let out = r.close();
    let statuses: Vec<u32> = out.iter().map(|x| x.status).collect();
    assert_eq!(
        statuses,
        vec![CANCELLED, CANCELLED, SUCCESS],
        "pending first, then the close"
    );
    assert_eq!(r.wait_worker_threads(0, THREAD_WAIT), 0);
    assert!(!r.be.is_open(DEV));
}

#[test]
fn drop_and_reset_stop_workers() {
    let mut r = Rig::new();
    r.open();
    let (_, _) = r.read_raw(4);
    r.be.reset();
    assert_eq!(r.wait_worker_threads(0, THREAD_WAIT), 0);
    assert!(r.be.poll_deferred().is_empty(), "reset forgets completions");
    r.open();
    assert_eq!(r.wait_worker_threads(1, THREAD_WAIT), 1);
    let name = r.name.clone();
    let Rig { be, .. } = r;
    drop(be);
    let want = format!("serial-{}", name.to_ascii_lowercase());
    let left = std::fs::read_dir("/proc/self/task")
        .expect("task")
        .flatten()
        .filter(|e| std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == want))
        .count();
    assert_eq!(left, 0, "dropping the backend joins the worker");
}

#[test]
fn device_hangup_fails_reads_without_spinning() {
    let mut r = Rig::new();
    r.open();
    let (rd, imm) = r.read_raw(4);
    assert!(imm.is_empty());
    let Rig {
        be,
        master,
        slave_keep,
        path,
        name,
        file,
        cid,
        notified,
        stash,
    } = r;
    drop(master); // the "adapter is unplugged"
    drop(slave_keep);
    let mut r = Rig {
        be,
        master: open_pty().0,
        slave_keep: open_pty().1,
        path,
        name,
        file,
        cid,
        notified,
        stash,
    };
    let x = r.await_cid(rd);
    assert_ne!(x.status, SUCCESS);
    assert_eq!(x.data().len(), 0);
    r.close();
}

#[test]
fn fresh_port_has_mstsc_defaults() {
    let mut r = Rig::new();
    r.open();
    let t = r.slave_termios();
    // SAFETY: valid termios.
    assert_eq!(unsafe { libc::cfgetospeed(&raw const t) }, libc::B9600);
    assert_eq!(unsafe { libc::cfgetispeed(&raw const t) }, libc::B9600);
    assert_eq!(t.c_cflag & libc::CSTOPB, 0);
    assert_eq!(
        r.ioctl(GET_TIMEOUTS, &[], 20).data(),
        le(&[200, 0, 5000, 0, 60_000]).as_slice()
    );
    // The default read: interval 200 ms after the first byte, TIMEOUT with the bytes.
    let (cid, _) = r.read_raw(10);
    r.master_write(b"hi");
    let x = r.await_cid(cid);
    assert_eq!((x.status, x.data()), (TIMEOUT, &b"hi"[..]));
    r.close();
}

#[test]
fn arbitrary_baud_rate_31250() {
    let mut r = Rig::new();
    r.open();
    let s = r.ioctl(SET_BAUD, &le(&[31250]), 0);
    if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        assert_eq!(s.status, SUCCESS);
        assert_eq!(r.ioctl(GET_BAUD, &[], 4).data(), le(&[31250]).as_slice());
        // A table rate afterwards reads back too.
        assert_eq!(r.ioctl(SET_BAUD, &le(&[9600]), 0).status, SUCCESS);
        assert_eq!(r.ioctl(GET_BAUD, &[], 4).data(), le(&[9600]).as_slice());
    } else {
        assert_eq!(s.status, INVALID_PARAMETER);
    }
    assert_eq!(r.ioctl(SET_BAUD, &le(&[0]), 0).status, INVALID_PARAMETER);
    r.close();
}

#[test]
fn hangup_with_only_a_wait_pending_completes_it() {
    let mut r = Rig::new();
    r.open();
    let (cid, imm) = r.ioctl_raw(SET_WAIT_MASK, &le(&[0x1]), 0);
    if imm.is_empty() {
        r.await_cid(cid);
    }
    let (wait, imm) = r.ioctl_raw(WAIT_ON_MASK, &[], 4);
    assert!(imm.is_empty());
    r.assert_pending(60);
    // Unplug: drop both ends of the pty (the backend keeps only its slave descriptor).
    let (m, s, _) = open_pty();
    r.master = m;
    r.slave_keep = s;
    // No wall-clock bound: the pending wait has no timer, so completing at all (before
    // `await_cid`'s 5 s deadline) proves the hangup woke it.
    let x = r.await_cid(wait);
    assert_eq!(x.status, 0xC000_009D, "STATUS_DEVICE_NOT_CONNECTED");
    // A new wait fails the same way.
    let (w2, imm) = r.ioctl_raw(WAIT_ON_MASK, &[], 4);
    let x = if imm.is_empty() {
        r.await_cid(w2)
    } else {
        imm[0].clone()
    };
    assert_eq!(x.status, 0xC000_009D);
    r.close();
}

#[test]
fn purge_and_close_keep_partial_read_data() {
    let mut r = Rig::new();
    r.open();
    r.timeouts([0; 5]);
    r.master_write(b"ab");
    let (rd, imm) = r.read_raw(8);
    assert!(imm.is_empty());
    r.assert_pending(60);
    let (pc, _) = r.ioctl_raw(PURGE, &le(&[0x02]), 0);
    let x = r.await_cid(rd);
    assert_eq!((x.status, x.data()), (CANCELLED, &b"ab"[..]));
    assert_eq!(r.await_cid(pc).status, SUCCESS);
    r.close();
}

#[test]
fn purge_bypasses_the_pending_cap() {
    let mut r = Rig::new();
    r.open();
    r.timeouts([0; 5]);
    for _ in 0..MAX_PENDING {
        let (_, imm) = r.read_raw(1);
        assert!(imm.is_empty());
    }
    let (pc, imm) = r.ioctl_raw(PURGE, &le(&[0x02]), 0);
    assert!(imm.is_empty(), "queued, not refused");
    let end = Instant::now() + Duration::from_secs(5);
    let mut seen = 0;
    while seen < MAX_PENDING + 1 {
        seen += r.be.poll_deferred().len();
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = pc;
    r.close();
}

#[test]
fn timeouts_are_read_when_the_request_starts() {
    let mut r = Rig::new();
    r.open();
    r.timeouts([0; 5]);
    let (a, _) = r.read_raw(1); // blocks forever with the zero timeouts
    let (b, _) = r.read_raw(1); // queued behind it
    r.assert_pending(40);
    r.timeouts([u32::MAX, 0, 0, 0, 0]); // changes what `b` will use once it starts
    r.master_write(b"x");
    let x = r.await_cid(a);
    assert_eq!((x.status, x.data()), (SUCCESS, &b"x"[..]));
    let y = r.await_cid(b);
    assert_eq!(
        (y.status, y.data().len()),
        (SUCCESS, 0),
        "immediate mode from the new timeouts"
    );
    r.close();
}
