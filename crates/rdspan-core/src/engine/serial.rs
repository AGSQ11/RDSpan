//! Serial port redirection (MS-RDPESP over RDPDR), Linux backend.
//!
//! `ironrdp-rdpdr-native` has no port handler outside Windows, so this module implements
//! [`RdpdrBackend::handle_port_io_request`] for the ports announced with
//! [`ironrdp_rdpdr::Rdpdr::with_port`]. A remote `COMn` maps to a local tty such as
//! `/dev/ttyS0` or `/dev/ttyUSB0`. Parallel ports are not supported.
//!
//! # Discovery ([`discover`], blocking, called from `rdpdr::prepare`)
//!
//! * `/dev/ttyS<n>` counts only when the kernel reports a real UART: the sysfs attribute
//!   `/sys/class/tty/ttyS<n>/type` is non-zero (nothing is opened, so no modem line is
//!   toggled by discovery). If sysfs lacks the attribute the node is opened and
//!   `TIOCGSERIAL` must report a type other than `PORT_UNKNOWN`.
//! * `/dev/ttyUSB<n>` and `/dev/ttyACM<n>` count when the node exists.
//! * A node the user cannot read and write is skipped (add the user to `dialout`).
//! * Names: `ttyS<n>` is `COM<n+1>`; USB and ACM adapters follow with the lowest free
//!   numbers (ttyUSB first, then ttyACM, each by number). At most [`MAX_PORTS`] ports.
//! * The settings key `rdspan serialports` (`rdspan serialports:s:/dev/ttyUSB0=COM3;...`
//!   in an `.rdp` file; mstsc has no equivalent) replaces discovery by an explicit
//!   `path=COMn` list. Each path must be an existing character device (a symlink to one
//!   is fine) without `..`.
//!
//! # Defaults
//!
//! A port opens raw at 9600 8N1 with the timeouts mstsc sets (read interval 200 ms,
//! read total constant 5 s, write total constant 60 s). Reads that end by a timer give
//! `STATUS_TIMEOUT` (with the bytes read so far, as serial.sys does); immediate mode
//! (interval `MAXULONG`, no totals) succeeds with whatever is buffered. An unplugged
//! device (poll hangup) fails pending reads, writes and `WAIT_ON_MASK` with
//! `STATUS_DEVICE_NOT_CONNECTED`. A panicking worker fails its requests the same way.
//!
//! # Thread model
//!
//! IRPs arrive on the session task. Create, close and every IOCTL that is a plain
//! syscall run inline there. Everything that can wait (reads, writes, flush,
//! `WAIT_ON_MASK`, purge, `SET_WAIT_MASK`) is queued to **one worker thread per open
//! port**, a `poll(2)` loop that owns the queues of pending requests. Workers push
//! finished responses into a shared queue and call the `notify` closure; the session
//! drains it with [`SerialBackend::poll_deferred`] (`Rdpdr::poll_deferred_messages`).
//! Closing a port stops its worker, which first completes everything pending with
//! `STATUS_CANCELLED`; those completions are returned ahead of the close response.
//! At most [`MAX_PENDING`] requests per port may be outstanding.

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ironrdp_core::{Decode, ReadCursor, encode_vec};
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{
    DeviceCloseResponse, DeviceControlResponse, DeviceCreateResponse, DeviceFlushBuffersResponse,
    DeviceIoRequest, DeviceIoResponse, DeviceReadResponse, DeviceWriteResponse, Information,
    NtStatus,
};
use ironrdp_rdpdr::pdu::esp::{PortIoCtlCode, PortIoRequest, SerialStatus, SerialTimeouts};
use ironrdp_svc::SvcMessage;
use tracing::{debug, info, warn};

#[cfg(test)]
mod tests;

/// Most ports announced at once.
pub const MAX_PORTS: usize = 16;
/// Most requests outstanding per open port.
pub const MAX_PENDING: usize = 64;
/// Largest read answered in one completion (partial reads are allowed by MS-RDPESP).
const READ_CAP: usize = 64 * 1024;
/// Period at which events, modem lines and flushes are sampled.
const TICK: Duration = Duration::from_millis(20);
/// How long a flush may wait for the output queue to drain.
const FLUSH_LIMIT: Duration = Duration::from_secs(5);
/// Timeouts a fresh port starts with (what mstsc configures): 200 ms interval, 5 s total
/// read, 60 s total write.
const DEFAULT_TIMEOUTS: SerialTimeouts = SerialTimeouts {
    read_interval_timeout: 200,
    read_total_timeout_multiplier: 0,
    read_total_timeout_constant: 5000,
    write_total_timeout_multiplier: 0,
    write_total_timeout_constant: 60_000,
};
/// Cap on computed total timeouts (a day), so the arithmetic cannot overflow `Instant`.
const MAX_TIMEOUT_MS: u64 = 86_400_000;

// `NtStatus` has a private field and no constants for these, so they are built on use.
fn status_timeout() -> NtStatus {
    NtStatus::from(0x0000_0102)
}
fn status_no_such_device() -> NtStatus {
    NtStatus::from(0xC000_000E)
}
fn status_device_not_connected() -> NtStatus {
    NtStatus::from(0xC000_009D)
}
fn status_io_device_error() -> NtStatus {
    NtStatus::from(0xC000_0185)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Completion callback: invoked from worker threads after they queued a response.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

// ---------------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------------

/// A local tty offered to the server as `name` (`COMn`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortSpec {
    /// Device node, e.g. `/dev/ttyUSB0`.
    pub path: PathBuf,
    /// DOS name announced to the server, e.g. `COM3`.
    pub name: String,
}

fn tty_number(file_name: &str, prefix: &str) -> Option<u32> {
    let rest = file_name.strip_prefix(prefix)?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

fn can_read_write(path: &Path) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated string.
    unsafe { libc::access(c.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
}

/// Whether `/dev/ttyS<n>` is a real UART: sysfs `type` non-zero, else open and ask the
/// driver. `sys` is the `/sys/class/tty` directory.
fn is_real_uart(dev: &Path, sys: &Path, name: &str) -> bool {
    if let Ok(t) = std::fs::read_to_string(sys.join(name).join("type")) {
        return t.trim().parse::<u32>().is_ok_and(|v| v != 0);
    }
    // Never open a node the user cannot use anyway.
    if !can_read_write(&dev.join(name)) {
        return false;
    }
    let Ok(c) = CString::new(dev.join(name).as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: valid path; the descriptor is wrapped immediately.
    let raw = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return false;
    }
    // SAFETY: `raw` is a freshly opened descriptor we own.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // struct serial_struct starts with `int type`; 0 is PORT_UNKNOWN.
    let mut buf = [0u8; 128];
    // SAFETY: TIOCGSERIAL (0x541E) fills at most sizeof(struct serial_struct) (< 128).
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), 0x541E as _, buf.as_mut_ptr()) };
    r == 0 && i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) != 0
}

/// Pure naming rule shared by [`discover_in`] and the tests: `ttyS<n>` is `COM<n+1>`,
/// the others take the lowest free numbers in the given order.
fn assign_names(serial: &[(u32, PathBuf)], others: Vec<PathBuf>) -> Vec<PortSpec> {
    let mut used: Vec<u32> = serial.iter().map(|(n, _)| n.saturating_add(1)).collect();
    let mut out: Vec<PortSpec> = serial
        .iter()
        .map(|(n, p)| PortSpec {
            path: p.clone(),
            name: format!("COM{}", n.saturating_add(1)),
        })
        .collect();
    let mut next = 1;
    for p in others {
        while used.contains(&next) {
            next += 1;
        }
        used.push(next);
        out.push(PortSpec {
            path: p,
            name: format!("COM{next}"),
        });
    }
    out.truncate(MAX_PORTS);
    out
}

/// Enumerate serial ports below `dev` (normally `/dev`), using `sys` (normally
/// `/sys/class/tty`) to tell real UARTs from the placeholder `ttyS*` nodes.
pub fn discover_in(dev: &Path, sys: &Path) -> Vec<PortSpec> {
    let Ok(rd) = std::fs::read_dir(dev) else {
        return Vec::new();
    };
    let mut serial: Vec<(u32, PathBuf)> = Vec::new();
    let mut usb: Vec<(u32, PathBuf)> = Vec::new();
    let mut acm: Vec<(u32, PathBuf)> = Vec::new();
    let mut denied = 0usize;
    for e in rd.flatten() {
        let fname = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        let (list, n) = if let Some(n) = tty_number(&fname, "ttyS") {
            if !is_real_uart(dev, sys, &fname) {
                continue;
            }
            (&mut serial, n)
        } else if let Some(n) = tty_number(&fname, "ttyUSB") {
            (&mut usb, n)
        } else if let Some(n) = tty_number(&fname, "ttyACM") {
            (&mut acm, n)
        } else {
            continue;
        };
        if !can_read_write(&path) {
            denied += 1;
            continue;
        }
        list.push((n, path));
    }
    if denied > 0 {
        info!(
            denied,
            "serial ports present but not accessible; add the user to the `dialout` group"
        );
    }
    serial.sort();
    usb.sort();
    acm.sort();
    let others = usb.into_iter().chain(acm).map(|(_, p)| p).collect();
    assign_names(&serial, others)
}

fn is_char_device(p: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(p).is_ok_and(|m| m.file_type().is_char_device())
}

/// Parse the override list `path=COMn;path=COMn` (also `,` separated). Entries with a
/// relative path or a `..` component, a path that is not an existing character device
/// (symlinks to one are fine), an invalid DOS name (1 to 7 printable ASCII characters
/// without `<>"/\|:`) or a repeated name or path are dropped.
pub fn parse_override(text: &str) -> Vec<PortSpec> {
    parse_override_with(text, &is_char_device)
}

fn parse_override_with(text: &str, exists: &dyn Fn(&Path) -> bool) -> Vec<PortSpec> {
    let mut out: Vec<PortSpec> = Vec::new();
    for item in text.split([';', ',']) {
        let Some((path, name)) = item.split_once('=') else {
            continue;
        };
        let (path, name) = (path.trim(), name.trim().to_ascii_uppercase());
        let name_ok = !name.is_empty()
            && name.len() <= 7
            && name.bytes().all(|b| {
                b.is_ascii_graphic()
                    && !matches!(b, b'<' | b'>' | b'"' | b'/' | b'\\' | b'|' | b':')
            });
        let parent = Path::new(path)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        if !path.starts_with('/') || parent || !name_ok || !exists(Path::new(path)) {
            warn!(
                item,
                "ignoring invalid serial port override entry (needs an existing character device)"
            );
            continue;
        }
        if out
            .iter()
            .any(|p| p.name == name || p.path.as_os_str() == path)
        {
            continue;
        }
        out.push(PortSpec {
            path: PathBuf::from(path),
            name,
        });
    }
    out.truncate(MAX_PORTS);
    out
}

/// Ports to redirect: the override list when given, else `/dev` discovery.
pub fn discover(override_list: Option<&str>) -> Vec<PortSpec> {
    match override_list {
        Some(text) => parse_override(text),
        None => discover_in(Path::new("/dev"), Path::new("/sys/class/tty")),
    }
}

// ---------------------------------------------------------------------------------
// errno / termios helpers
// ---------------------------------------------------------------------------------

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Map an errno to the closest NTSTATUS.
pub fn status_from_errno(e: i32) -> NtStatus {
    match e {
        libc::ENOENT => NtStatus::NO_SUCH_FILE,
        libc::ENODEV | libc::ENXIO => status_no_such_device(),
        libc::EACCES | libc::EPERM => NtStatus::ACCESS_DENIED,
        libc::EBUSY => NtStatus::SHARING_VIOLATION,
        libc::EINVAL => NtStatus::INVALID_PARAMETER,
        libc::ENOTTY | libc::ENOSYS | libc::EOPNOTSUPP => NtStatus::NOT_SUPPORTED,
        libc::EIO => status_io_device_error(),
        libc::EPIPE | libc::EHOSTDOWN => status_device_not_connected(),
        libc::ENOMEM | libc::ENOBUFS | libc::EMFILE | libc::ENFILE => {
            NtStatus::INSUFFICIENT_RESOURCES
        }
        libc::EINTR | libc::ECANCELED => NtStatus::CANCELLED,
        _ => NtStatus::UNSUCCESSFUL,
    }
}

/// Arbitrary baud rates through `TCGETS2`/`TCSETS2` (`BOTHER`), on the Linux
/// architectures that share the generic ioctl numbers.
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )
))]
mod bother {
    use std::os::fd::RawFd;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Termios2 {
        c_iflag: u32,
        c_oflag: u32,
        c_cflag: u32,
        c_lflag: u32,
        c_line: u8,
        c_cc: [u8; 19],
        c_ispeed: u32,
        c_ospeed: u32,
    }

    const TCGETS2: u32 = 0x802C_542A;
    const TCSETS2: u32 = 0x402C_542B;
    const CBAUD: u32 = 0o010_017;
    const BOTHER: u32 = 0o010_000;

    fn get(fd: RawFd) -> Option<Termios2> {
        let mut t = Termios2::default();
        // SAFETY: TCGETS2 fills a `struct termios2`, which `Termios2` mirrors.
        let r = unsafe { libc::ioctl(fd, TCGETS2 as _, &raw mut t) };
        (r == 0).then_some(t)
    }

    pub fn get_speed(fd: RawFd) -> Option<u32> {
        get(fd).map(|t| t.c_ospeed).filter(|s| *s != 0)
    }

    pub fn set_speed(fd: RawFd, baud: u32) -> Result<(), i32> {
        let mut t = get(fd).ok_or_else(super::errno)?;
        t.c_cflag = (t.c_cflag & !CBAUD) | BOTHER;
        t.c_ispeed = baud;
        t.c_ospeed = baud;
        // SAFETY: TCSETS2 reads a `struct termios2`.
        if unsafe { libc::ioctl(fd, TCSETS2 as _, &raw const t) } == 0 {
            Ok(())
        } else {
            Err(super::errno())
        }
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )
)))]
mod bother {
    use std::os::fd::RawFd;

    pub fn get_speed(_fd: RawFd) -> Option<u32> {
        None
    }

    pub fn set_speed(_fd: RawFd, _baud: u32) -> Result<(), i32> {
        Err(libc::EINVAL)
    }
}

const BAUDS: &[(u32, libc::speed_t)] = &[
    (50, libc::B50),
    (75, libc::B75),
    (110, libc::B110),
    (134, libc::B134),
    (150, libc::B150),
    (200, libc::B200),
    (300, libc::B300),
    (600, libc::B600),
    (1200, libc::B1200),
    (1800, libc::B1800),
    (2400, libc::B2400),
    (4800, libc::B4800),
    (9600, libc::B9600),
    (19200, libc::B19200),
    (38400, libc::B38400),
    (57600, libc::B57600),
    (115_200, libc::B115200),
    (230_400, libc::B230400),
    (460_800, libc::B460800),
    (500_000, libc::B500000),
    (576_000, libc::B576000),
    (921_600, libc::B921600),
    (1_000_000, libc::B1000000),
    (1_152_000, libc::B1152000),
    (1_500_000, libc::B1500000),
    (2_000_000, libc::B2000000),
    (2_500_000, libc::B2500000),
    (3_000_000, libc::B3000000),
    (3_500_000, libc::B3500000),
    (4_000_000, libc::B4000000),
];

fn speed_for(baud: u32) -> Option<libc::speed_t> {
    BAUDS.iter().find(|(b, _)| *b == baud).map(|(_, s)| *s)
}

fn baud_for(speed: libc::speed_t) -> Option<u32> {
    BAUDS.iter().find(|(_, s)| *s == speed).map(|(b, _)| *b)
}

fn get_termios(fd: RawFd) -> Result<libc::termios, i32> {
    // SAFETY: an all-zero termios is a valid out parameter for tcgetattr.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `t` is valid for writes.
    if unsafe { libc::tcgetattr(fd, &raw mut t) } == 0 {
        Ok(t)
    } else {
        Err(errno())
    }
}

fn set_termios(fd: RawFd, t: &libc::termios) -> Result<(), i32> {
    // SAFETY: `t` is a valid termios.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, t) } == 0 {
        Ok(())
    } else {
        Err(errno())
    }
}

fn modify_termios(
    fd: RawFd,
    f: impl FnOnce(&mut libc::termios) -> Result<(), NtStatus>,
) -> NtStatus {
    let mut t = match get_termios(fd) {
        Ok(t) => t,
        Err(e) => return status_from_errno(e),
    };
    if let Err(s) = f(&mut t) {
        return s;
    }
    match set_termios(fd, &t) {
        Ok(()) => NtStatus::SUCCESS,
        Err(e) => status_from_errno(e),
    }
}

fn ioctl_int(fd: RawFd, req: libc::c_ulong, v: &mut libc::c_int) -> Result<(), i32> {
    // SAFETY: `v` is a valid int for the requests used here (TIOCMGET/BIS/BIC, FIONREAD,
    // TIOCOUTQ).
    if unsafe { libc::ioctl(fd, req as _, std::ptr::from_mut(v)) } == 0 {
        Ok(())
    } else {
        Err(errno())
    }
}

fn modem_get(fd: RawFd) -> Option<libc::c_int> {
    let mut v = 0;
    ioctl_int(fd, libc::TIOCMGET, &mut v).ok().map(|()| v)
}

/// Set or clear modem lines. A device without modem control (pty, some USB bridges)
/// answers EINVAL/ENOTTY; that is not an error for the server.
fn modem_set(fd: RawFd, bits: libc::c_int, on: bool) -> NtStatus {
    let mut v = bits;
    let req = if on { libc::TIOCMBIS } else { libc::TIOCMBIC };
    match ioctl_int(fd, req, &mut v) {
        Ok(()) => NtStatus::SUCCESS,
        Err(libc::EINVAL | libc::ENOTTY | libc::EOPNOTSUPP) => {
            debug!("device has no modem control lines");
            NtStatus::SUCCESS
        }
        Err(e) => status_from_errno(e),
    }
}

fn queue_len(fd: RawFd, req: libc::c_ulong) -> i32 {
    let mut v = 0;
    let _ = ioctl_int(fd, req, &mut v);
    v.max(0)
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
struct ICount {
    cts: i32,
    dsr: i32,
    rng: i32,
    dcd: i32,
    rx: i32,
    tx: i32,
    frame: i32,
    overrun: i32,
    parity: i32,
    brk: i32,
    buf_overrun: i32,
    reserved: [i32; 9],
}

#[cfg(target_os = "linux")]
fn icount(fd: RawFd) -> Option<ICount> {
    let mut c = ICount::default();
    // SAFETY: TIOCGICOUNT (0x545D) fills a `struct serial_icounter_struct`, which `ICount`
    // mirrors field for field.
    let r = unsafe { libc::ioctl(fd, 0x545D as _, &raw mut c) };
    (r == 0).then_some(c)
}

#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ICount {
    cts: i32,
    dsr: i32,
    rng: i32,
    dcd: i32,
    rx: i32,
    tx: i32,
    frame: i32,
    overrun: i32,
    parity: i32,
    brk: i32,
}

#[cfg(not(target_os = "linux"))]
fn icount(_fd: RawFd) -> Option<ICount> {
    None
}

// SERIAL_EV_* wait-mask bits.
const EV_RXCHAR: u32 = 0x0001;
const EV_TXEMPTY: u32 = 0x0004;
const EV_CTS: u32 = 0x0008;
const EV_DSR: u32 = 0x0010;
const EV_RLSD: u32 = 0x0020;
const EV_BREAK: u32 = 0x0040;
const EV_ERR: u32 = 0x0080;
const EV_RING: u32 = 0x0100;
const EV_PERR: u32 = 0x0200;

// ---------------------------------------------------------------------------------
// Shared per-port state
// ---------------------------------------------------------------------------------

#[derive(Debug)]
struct PortState {
    timeouts: SerialTimeouts,
    wait_mask: u32,
    chars: [u8; 6],
    handflow: [u32; 4],
    /// Stop-bits code last set (1 means 1.5, kept so `GET_LINE_CONTROL` can answer it).
    stop_code: u8,
    dtr: bool,
    rts: bool,
    rx_count: u32,
    tx_count: u32,
    /// Termios found at open, restored at close.
    saved: Option<libc::termios>,
}

/// Completed responses waiting for the session to drain them.
struct Outbox {
    done: Mutex<Vec<RdpdrPdu>>,
    notify: Notify,
}

impl Outbox {
    fn push(&self, items: Vec<RdpdrPdu>) {
        if items.is_empty() {
            return;
        }
        lock(&self.done).extend(items);
        (self.notify)();
    }

    fn take(&self) -> Vec<RdpdrPdu> {
        std::mem::take(&mut *lock(&self.done))
    }
}

#[derive(Debug)]
enum Cmd {
    Read { hdr: DeviceIoRequest, len: usize },
    Write { hdr: DeviceIoRequest, data: Vec<u8> },
    Flush { hdr: DeviceIoRequest },
    Wait { hdr: DeviceIoRequest },
    SetMask { hdr: DeviceIoRequest, mask: u32 },
    Purge { hdr: DeviceIoRequest, flags: u32 },
    Stop,
}

struct PortIo {
    fd: OwnedFd,
    state: Mutex<PortState>,
    cmds: Mutex<VecDeque<Cmd>>,
    wake_r: OwnedFd,
    wake_w: OwnedFd,
    pending: AtomicUsize,
    stop: AtomicBool,
    /// The worker panicked: new requests fail.
    dead: AtomicBool,
    out: Arc<Outbox>,
}

impl PortIo {
    fn raw(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn wake(&self) {
        let b = 1u8;
        // SAFETY: writing one byte from a valid buffer to our own pipe; a full pipe
        // (EAGAIN) already guarantees a pending wakeup.
        unsafe { libc::write(self.wake_w.as_raw_fd(), std::ptr::from_ref(&b).cast(), 1) };
    }

    fn submit(&self, cmd: Cmd) -> bool {
        self.submit_inner(cmd, false)
    }

    /// Like [`Self::submit`] but exempt from the outstanding-request cap (purge and mask
    /// changes must always be able to free a full queue).
    fn submit_force(&self, cmd: Cmd) -> bool {
        self.submit_inner(cmd, true)
    }

    fn submit_inner(&self, cmd: Cmd, force: bool) -> bool {
        if !matches!(cmd, Cmd::Stop) {
            if self.dead.load(Ordering::Acquire) {
                return false;
            }
            if !force && self.pending.load(Ordering::Acquire) >= MAX_PENDING {
                return false;
            }
            self.pending.fetch_add(1, Ordering::AcqRel);
        }
        lock(&self.cmds).push_back(cmd);
        self.wake();
        true
    }
}

fn pipe_pair() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` has room for the two descriptors.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned two fresh descriptors we own.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

// ---------------------------------------------------------------------------------
// Response builders
// ---------------------------------------------------------------------------------

fn read_rsp(hdr: &DeviceIoRequest, s: NtStatus, data: Vec<u8>) -> RdpdrPdu {
    RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
        device_io_reply: DeviceIoResponse::new(hdr.clone(), s),
        read_data: data,
    })
}

fn write_rsp(hdr: &DeviceIoRequest, s: NtStatus, n: usize) -> RdpdrPdu {
    RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
        device_io_reply: DeviceIoResponse::new(hdr.clone(), s),
        length: u32::try_from(n).unwrap_or(u32::MAX),
    })
}

fn ctl_rsp(hdr: &DeviceIoRequest, s: NtStatus, out: Vec<u8>) -> RdpdrPdu {
    RdpdrPdu::DeviceControlResponse(DeviceControlResponse::with_raw_output(hdr.clone(), s, out))
}

fn flush_rsp(hdr: &DeviceIoRequest, s: NtStatus) -> RdpdrPdu {
    RdpdrPdu::DeviceFlushBuffersResponse(DeviceFlushBuffersResponse {
        device_io_response: DeviceIoResponse::new(hdr.clone(), s),
    })
}

// ---------------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------------

struct ReadJob {
    hdr: DeviceIoRequest,
    /// Bytes the server asked for (timeout arithmetic) and the capped buffer length.
    asked: usize,
    len: usize,
    t: SerialTimeouts,
    buf: Vec<u8>,
    started: Option<Instant>,
    last: Option<Instant>,
}

enum WriteItem {
    Data {
        hdr: DeviceIoRequest,
        data: Vec<u8>,
        off: usize,
        t: SerialTimeouts,
        started: Option<Instant>,
    },
    Flush {
        hdr: DeviceIoRequest,
        started: Option<Instant>,
    },
}

enum ReadMode {
    Immediate,
    FirstByte(Duration),
    General {
        total: Option<Duration>,
        interval: Option<Duration>,
    },
}

fn read_mode(t: &SerialTimeouts, asked: usize) -> ReadMode {
    let (ri, rm, rc) = (
        t.read_interval_timeout,
        t.read_total_timeout_multiplier,
        t.read_total_timeout_constant,
    );
    if ri == u32::MAX && rm == 0 && rc == 0 {
        return ReadMode::Immediate;
    }
    if ri == u32::MAX && rm == u32::MAX && rc != 0 && rc != u32::MAX {
        return ReadMode::FirstByte(Duration::from_millis(u64::from(rc)));
    }
    let total = u64::from(rm)
        .saturating_mul(asked as u64)
        .saturating_add(u64::from(rc))
        .min(MAX_TIMEOUT_MS);
    ReadMode::General {
        total: (total > 0).then(|| Duration::from_millis(total)),
        interval: (ri != 0 && ri != u32::MAX).then(|| Duration::from_millis(u64::from(ri))),
    }
}

#[derive(Default)]
struct EvTrack {
    ic: Option<ICount>,
    last_inq: i32,
    last_ms: i32,
}

struct Worker {
    io: Arc<PortIo>,
    reads: VecDeque<ReadJob>,
    writes: VecDeque<WriteItem>,
    wait: Option<DeviceIoRequest>,
    mask: u32,
    latched: u32,
    ev: EvTrack,
    tx_pending: bool,
    hup: bool,
    out: Vec<RdpdrPdu>,
}

impl Worker {
    fn new(io: Arc<PortIo>) -> Self {
        Self {
            io,
            reads: VecDeque::new(),
            writes: VecDeque::new(),
            wait: None,
            mask: 0,
            latched: 0,
            ev: EvTrack::default(),
            tx_pending: false,
            hup: false,
            out: Vec::new(),
        }
    }

    fn finish(&mut self, pdu: RdpdrPdu) {
        self.io.pending.fetch_sub(1, Ordering::AcqRel);
        self.out.push(pdu);
    }

    fn flush_out(&mut self) {
        let items = std::mem::take(&mut self.out);
        self.io.out.push(items);
    }

    fn baseline(&mut self) {
        let fd = self.io.raw();
        self.ev.ic = icount(fd);
        self.ev.last_inq = queue_len(fd, libc::FIONREAD);
        self.ev.last_ms = modem_get(fd).unwrap_or(0);
    }

    fn apply(&mut self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::Stop => return true,
            Cmd::Read { hdr, len } => {
                if len == 0 {
                    self.finish(read_rsp(&hdr, NtStatus::SUCCESS, Vec::new()));
                } else {
                    self.reads.push_back(ReadJob {
                        hdr,
                        asked: len,
                        len: len.min(READ_CAP),
                        // Timeouts are taken when the request starts running.
                        t: SerialTimeouts::default(),
                        buf: Vec::new(),
                        started: None,
                        last: None,
                    });
                }
            }
            Cmd::Write { hdr, data } => {
                if data.is_empty() {
                    self.finish(write_rsp(&hdr, NtStatus::SUCCESS, 0));
                } else {
                    self.writes.push_back(WriteItem::Data {
                        hdr,
                        data,
                        off: 0,
                        t: SerialTimeouts::default(),
                        started: None,
                    });
                }
            }
            Cmd::Flush { hdr } => self
                .writes
                .push_back(WriteItem::Flush { hdr, started: None }),
            Cmd::Wait { hdr } => {
                if self.hup {
                    self.finish(ctl_rsp(&hdr, status_device_not_connected(), Vec::new()));
                } else if self.wait.is_some() || self.mask == 0 {
                    self.finish(ctl_rsp(&hdr, NtStatus::INVALID_PARAMETER, Vec::new()));
                } else {
                    self.wait = Some(hdr);
                }
            }
            Cmd::SetMask { hdr, mask } => {
                if let Some(w) = self.wait.take() {
                    self.finish(ctl_rsp(&w, NtStatus::SUCCESS, 0u32.to_le_bytes().to_vec()));
                }
                self.mask = mask;
                self.latched = 0;
                if mask != 0 {
                    self.baseline();
                }
                self.finish(ctl_rsp(&hdr, NtStatus::SUCCESS, Vec::new()));
            }
            Cmd::Purge { hdr, flags } => {
                if flags & 0x01 != 0 {
                    while let Some(item) = self.writes.pop_front() {
                        let p = match item {
                            WriteItem::Data { hdr, off, .. } => {
                                write_rsp(&hdr, NtStatus::CANCELLED, off)
                            }
                            WriteItem::Flush { hdr, .. } => flush_rsp(&hdr, NtStatus::CANCELLED),
                        };
                        self.finish(p);
                    }
                }
                if flags & 0x02 != 0 {
                    while let Some(j) = self.reads.pop_front() {
                        self.finish(read_rsp(&j.hdr, NtStatus::CANCELLED, j.buf));
                    }
                }
                let fd = self.io.raw();
                if flags & 0x04 != 0 {
                    // SAFETY: plain tcflush on our descriptor.
                    unsafe { libc::tcflush(fd, libc::TCOFLUSH) };
                }
                if flags & 0x08 != 0 {
                    // SAFETY: as above.
                    unsafe { libc::tcflush(fd, libc::TCIFLUSH) };
                    self.ev.last_inq = 0;
                }
                self.finish(ctl_rsp(&hdr, NtStatus::SUCCESS, Vec::new()));
            }
        }
        false
    }

    /// Complete everything pending with `status`; reads and writes keep their partial
    /// counts.
    fn fail_all(&mut self, status: NtStatus) {
        while let Some(j) = self.reads.pop_front() {
            self.finish(read_rsp(&j.hdr, status, j.buf));
        }
        while let Some(item) = self.writes.pop_front() {
            let p = match item {
                WriteItem::Data { hdr, off, .. } => write_rsp(&hdr, status, off),
                WriteItem::Flush { hdr, .. } => flush_rsp(&hdr, status),
            };
            self.finish(p);
        }
        if let Some(w) = self.wait.take() {
            self.finish(ctl_rsp(&w, status, Vec::new()));
        }
    }

    fn cancel_all(&mut self) {
        self.fail_all(NtStatus::CANCELLED);
    }

    /// The worker panicked: fail whatever is pending or still queued.
    fn die(&mut self) {
        self.io.dead.store(true, Ordering::Release);
        let cmds: Vec<Cmd> = lock(&self.io.cmds).drain(..).collect();
        for c in cmds {
            self.apply(c);
        }
        self.fail_all(status_device_not_connected());
        self.flush_out();
    }

    /// Progress the head read. Returns whether it completed.
    fn step_read(&mut self) -> bool {
        let fd = self.io.raw();
        let hup = self.hup;
        let io = Arc::clone(&self.io);
        let Some(job) = self.reads.front_mut() else {
            return false;
        };
        let now = Instant::now();
        if job.started.is_none() {
            job.t = lock(&io.state).timeouts;
        }
        let started = *job.started.get_or_insert(now);
        let mut fatal: Option<NtStatus> = None;
        let mut got = 0usize;
        while job.buf.len() < job.len {
            let mut chunk = [0u8; 4096];
            let want = chunk.len().min(job.len - job.buf.len());
            // SAFETY: `chunk` is valid for `want` bytes.
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), want) };
            if n > 0 {
                let n = n.unsigned_abs();
                job.buf.extend_from_slice(&chunk[..n]);
                job.last = Some(Instant::now());
                got += n;
            } else if n == 0 {
                if hup {
                    fatal = Some(status_device_not_connected());
                }
                break;
            } else {
                match errno() {
                    libc::EAGAIN | libc::EINTR => {}
                    e => fatal = Some(status_from_errno(e)),
                }
                break;
            }
        }
        let now = Instant::now();
        let mode = read_mode(&job.t, job.asked);
        let full = job.buf.len() >= job.len;
        let timer_expired = match mode {
            ReadMode::Immediate => false,
            ReadMode::FirstByte(d) => job.buf.is_empty() && now >= started + d,
            ReadMode::General { total, interval } => {
                total.is_some_and(|d| now >= started + d)
                    || interval.is_some_and(|d| job.last.is_some_and(|l| now >= l + d))
            }
        };
        let first_byte_done = matches!(mode, ReadMode::FirstByte(_)) && !job.buf.is_empty();
        // Immediate mode, a full buffer and the first byte of the MAXULONG/MAXULONG mode
        // succeed; a timer running out is STATUS_TIMEOUT even with partial data (serial.sys).
        let success_end = full || matches!(mode, ReadMode::Immediate) || first_byte_done;
        let ended = success_end || timer_expired || fatal.is_some();
        if got > 0 {
            let mut s = lock(&self.io.state);
            s.rx_count = s.rx_count.wrapping_add(u32::try_from(got).unwrap_or(0));
            drop(s);
            self.ev.last_inq = (self.ev.last_inq - i32::try_from(got).unwrap_or(0)).max(0);
        }
        if !ended {
            return false;
        }
        let Some(job) = self.reads.pop_front() else {
            return false;
        };
        let status = if success_end {
            NtStatus::SUCCESS
        } else if timer_expired {
            status_timeout()
        } else {
            match fatal {
                Some(s) if job.buf.is_empty() => s,
                _ => NtStatus::SUCCESS,
            }
        };
        self.finish(read_rsp(&job.hdr, status, job.buf));
        true
    }

    fn step_write(&mut self) -> bool {
        let fd = self.io.raw();
        let io = Arc::clone(&self.io);
        let Some(item) = self.writes.front_mut() else {
            return false;
        };
        let now = Instant::now();
        let done = match item {
            WriteItem::Data {
                hdr,
                data,
                off,
                t,
                started,
            } => {
                if started.is_none() {
                    *t = lock(&io.state).timeouts;
                }
                let started = *started.get_or_insert(now);
                let mut fatal = None;
                while *off < data.len() {
                    // SAFETY: the slice is valid for its length.
                    let n =
                        unsafe { libc::write(fd, data[*off..].as_ptr().cast(), data.len() - *off) };
                    if n > 0 {
                        *off += n.unsigned_abs();
                    } else if n < 0 {
                        match errno() {
                            libc::EAGAIN => break,
                            libc::EINTR => {}
                            e => {
                                fatal = Some(status_from_errno(e));
                                break;
                            }
                        }
                    } else {
                        break;
                    }
                }
                let total = u64::from(t.write_total_timeout_multiplier)
                    .saturating_mul(data.len() as u64)
                    .saturating_add(u64::from(t.write_total_timeout_constant))
                    .min(MAX_TIMEOUT_MS);
                let timed_out = total > 0 && now >= started + Duration::from_millis(total);
                if *off == data.len() {
                    Some((write_rsp(hdr, NtStatus::SUCCESS, *off), true))
                } else if let Some(s) = fatal {
                    Some((write_rsp(hdr, s, *off), false))
                } else if timed_out {
                    Some((write_rsp(hdr, status_timeout(), *off), false))
                } else {
                    None
                }
            }
            WriteItem::Flush { hdr, started } => {
                let started = *started.get_or_insert(now);
                if queue_len(fd, libc::TIOCOUTQ) == 0 {
                    Some((flush_rsp(hdr, NtStatus::SUCCESS), false))
                } else if now >= started + FLUSH_LIMIT {
                    Some((flush_rsp(hdr, status_timeout()), false))
                } else {
                    None
                }
            }
        };
        let Some((pdu, wrote)) = done else {
            return false;
        };
        if let Some(WriteItem::Data { data, .. }) = self.writes.front() {
            let n = u32::try_from(data.len()).unwrap_or(0);
            if wrote {
                let mut s = lock(&self.io.state);
                s.tx_count = s.tx_count.wrapping_add(n);
            }
        }
        self.writes.pop_front();
        self.tx_pending |= wrote;
        self.finish(pdu);
        true
    }

    /// Sample counters and modem lines, latching the events selected by the mask.
    fn sample(&mut self) {
        let fd = self.io.raw();
        let mut found = 0u32;
        if let Some(ic) = icount(fd) {
            if let Some(p) = self.ev.ic {
                let chg = |a: i32, b: i32| a != b;
                if chg(ic.rx, p.rx) {
                    found |= EV_RXCHAR;
                }
                if chg(ic.cts, p.cts) {
                    found |= EV_CTS;
                }
                if chg(ic.dsr, p.dsr) {
                    found |= EV_DSR;
                }
                if chg(ic.dcd, p.dcd) {
                    found |= EV_RLSD;
                }
                if chg(ic.rng, p.rng) {
                    found |= EV_RING;
                }
                if chg(ic.brk, p.brk) {
                    found |= EV_BREAK;
                }
                if chg(ic.frame, p.frame) || chg(ic.overrun, p.overrun) || chg(ic.parity, p.parity)
                {
                    found |= EV_ERR;
                }
                if chg(ic.parity, p.parity) {
                    found |= EV_PERR;
                }
            }
            self.ev.ic = Some(ic);
        } else {
            let inq = queue_len(fd, libc::FIONREAD);
            if inq > self.ev.last_inq {
                found |= EV_RXCHAR;
            }
            self.ev.last_inq = inq;
            if let Some(ms) = modem_get(fd) {
                let d = ms ^ self.ev.last_ms;
                if d & libc::TIOCM_CTS != 0 {
                    found |= EV_CTS;
                }
                if d & libc::TIOCM_DSR != 0 {
                    found |= EV_DSR;
                }
                if d & libc::TIOCM_CD != 0 {
                    found |= EV_RLSD;
                }
                if d & libc::TIOCM_RI != 0 {
                    found |= EV_RING;
                }
                self.ev.last_ms = ms;
            }
        }
        if self.tx_pending && queue_len(fd, libc::TIOCOUTQ) == 0 {
            found |= EV_TXEMPTY;
            self.tx_pending = false;
        }
        self.latched |= found & self.mask;
    }

    fn step(&mut self) {
        while self.step_read() {}
        while self.step_write() {}
        if self.hup
            && let Some(w) = self.wait.take()
        {
            self.finish(ctl_rsp(&w, status_device_not_connected(), Vec::new()));
        }
        if self.mask != 0 {
            self.sample();
            if self.latched != 0
                && let Some(w) = self.wait.take()
            {
                let ev = std::mem::take(&mut self.latched);
                self.finish(ctl_rsp(&w, NtStatus::SUCCESS, ev.to_le_bytes().to_vec()));
            }
        }
    }

    /// Events to poll for and the timeout in milliseconds (-1 forever).
    fn plan(&self) -> (i16, bool, i32) {
        let now = Instant::now();
        let mut events = 0i16;
        let mut next: Option<Instant> = None;
        let mut note = |t: Instant| next = Some(next.map_or(t, |n| n.min(t)));
        if let Some(j) = self.reads.front() {
            events |= libc::POLLIN;
            let started = j.started.unwrap_or(now);
            match read_mode(&j.t, j.asked) {
                ReadMode::Immediate => note(now),
                ReadMode::FirstByte(d) => note(started + d),
                ReadMode::General { total, interval } => {
                    if let Some(d) = total {
                        note(started + d);
                    }
                    if let (Some(d), Some(l)) = (interval, j.last) {
                        note(l + d);
                    }
                }
            }
        }
        match self.writes.front() {
            Some(WriteItem::Data {
                t, data, started, ..
            }) => {
                events |= libc::POLLOUT;
                let total = u64::from(t.write_total_timeout_multiplier)
                    .saturating_mul(data.len() as u64)
                    .saturating_add(u64::from(t.write_total_timeout_constant))
                    .min(MAX_TIMEOUT_MS);
                if total > 0 {
                    note(started.unwrap_or(now) + Duration::from_millis(total));
                }
            }
            Some(WriteItem::Flush { .. }) => note(now + Duration::from_millis(10)),
            None => {}
        }
        if self.mask != 0 {
            note(now + TICK);
        }
        let ms = next.map_or(-1, |t| {
            let d = t.saturating_duration_since(now);
            i32::try_from(d.as_millis())
                .unwrap_or(i32::MAX - 1)
                .saturating_add(1)
        });
        let ms = if self.hup && ms < 0 { 20 } else { ms };
        (events, self.hup, ms)
    }

    fn run(&mut self) {
        let io = Arc::clone(&self.io);
        loop {
            let cmds: Vec<Cmd> = lock(&io.cmds).drain(..).collect();
            let mut stop = io.stop.load(Ordering::Acquire);
            for c in cmds {
                stop |= self.apply(c);
            }
            if stop {
                self.cancel_all();
                self.flush_out();
                return;
            }
            self.step();
            self.flush_out();
            let (events, hup, ms) = self.plan();
            let mut fds = [
                libc::pollfd {
                    fd: io.wake_r.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: io.raw(),
                    events,
                    revents: 0,
                },
            ];
            // The tty is always polled (even with no events POLLHUP/POLLERR are reported,
            // which is how a pending wait learns of an unplugged adapter) and left out
            // once the hangup was seen, since it would report it forever.
            let n = if hup { 1 } else { 2 };
            // SAFETY: `fds` holds `n` valid pollfd entries.
            unsafe { libc::poll(fds.as_mut_ptr(), n, ms) };
            if fds[0].revents != 0 {
                let mut sink = [0u8; 64];
                // SAFETY: draining our own non-blocking pipe into a local buffer.
                while unsafe { libc::read(io.wake_r.as_raw_fd(), sink.as_mut_ptr().cast(), 64) } > 0
                {
                }
            }
            if n == 2 && fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                self.hup = true;
            }
        }
    }
}

// ---------------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------------

struct OpenPort {
    file_id: u32,
    /// `None` once shut down (the descriptor is closed on a detached thread).
    io: Option<Arc<PortIo>>,
    thread: Option<JoinHandle<()>>,
}

/// Put the tty back the way we found it and drop exclusivity.
fn restore_tty(io: &PortIo) {
    let saved = lock(&io.state).saved;
    if let Some(t) = saved {
        let _ = set_termios(io.raw(), &t);
    }
    // SAFETY: releasing the exclusive flag on our descriptor.
    unsafe { libc::ioctl(io.raw(), libc::TIOCNXCL as _) };
}

impl OpenPort {
    /// Stop the worker (it completes everything pending with `STATUS_CANCELLED`),
    /// restore the tty settings found at open and discard queued output. The descriptor
    /// itself is closed on a detached thread: with output stuck behind flow control the
    /// kernel's closing wait can last many seconds and must not stall the session.
    fn shutdown(&mut self) {
        let Some(io) = self.io.take() else {
            return;
        };
        io.stop.store(true, Ordering::Release);
        io.submit(Cmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        restore_tty(&io);
        // SAFETY: plain tcflush on our descriptor.
        unsafe { libc::tcflush(io.raw(), libc::TCOFLUSH) };
        let _ = std::thread::Builder::new()
            .name("serial-close".into())
            .spawn(move || drop(io));
    }
}

impl Drop for OpenPort {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Port {
    path: PathBuf,
    name: String,
    open: Option<OpenPort>,
}

/// Serial port backend: owns every announced port and its worker.
pub struct SerialBackend {
    out: Arc<Outbox>,
    ports: HashMap<u32, Port>,
    next_file: u32,
}

impl std::fmt::Debug for SerialBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerialBackend")
            .field("ports", &self.ports.len())
            .finish_non_exhaustive()
    }
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

impl SerialBackend {
    /// New backend for `ports` (device id, path, DOS name). `notify` is called from worker
    /// threads whenever a completion can be drained with [`Self::poll_deferred`].
    pub fn new(ports: Vec<(u32, PathBuf, String)>, notify: Notify) -> Self {
        Self {
            out: Arc::new(Outbox {
                done: Mutex::new(Vec::new()),
                notify,
            }),
            ports: ports
                .into_iter()
                .map(|(id, path, name)| {
                    (
                        id,
                        Port {
                            path,
                            name,
                            open: None,
                        },
                    )
                })
                .collect(),
            next_file: 1,
        }
    }

    /// Whether `device_id` is one of our ports.
    pub fn owns(&self, device_id: u32) -> bool {
        self.ports.contains_key(&device_id)
    }

    /// Whether the port behind `device_id` is currently open.
    #[cfg(test)]
    pub fn is_open(&self, device_id: u32) -> bool {
        self.ports.get(&device_id).is_some_and(|p| p.open.is_some())
    }

    /// Completions finished by workers since the last call.
    pub fn poll_deferred(&mut self) -> Vec<SvcMessage> {
        self.out.take().into_iter().map(SvcMessage::from).collect()
    }

    /// Close one port (server rejected it or sequence reset); completions are dropped.
    pub fn close_device(&mut self, device_id: u32) {
        if let Some(p) = self.ports.get_mut(&device_id) {
            p.open = None;
        }
    }

    /// New RDPDR sequence or end of session: close everything, forget completions.
    pub fn reset(&mut self) {
        for p in self.ports.values_mut() {
            p.open = None;
        }
        self.out.take();
    }

    fn open_port(&mut self, device_id: u32) -> Result<u32, NtStatus> {
        let file_id = self.next_file;
        let out = Arc::clone(&self.out);
        let port = self
            .ports
            .get_mut(&device_id)
            .ok_or(NtStatus::INVALID_HANDLE)?;
        if port.open.is_some() {
            return Err(NtStatus::SHARING_VIOLATION);
        }
        let c = CString::new(port.path.as_os_str().as_bytes())
            .map_err(|_| NtStatus::OBJECT_NAME_INVALID)?;
        // SAFETY: valid NUL-terminated path.
        let raw = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let e = errno();
            warn!(port = %port.name, path = %port.path.display(), errno = e, "cannot open serial port (is the user in the `dialout` group?)");
            return Err(status_from_errno(e));
        }
        // SAFETY: `raw` is a freshly opened descriptor we own.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: isatty only inspects the descriptor.
        if unsafe { libc::isatty(fd.as_raw_fd()) } != 1 {
            return Err(NtStatus::NOT_SUPPORTED);
        }
        // Exclusive: a second opener (ModemManager, minicom) gets EBUSY. Best effort.
        // SAFETY: TIOCEXCL takes no argument.
        unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCEXCL as _) };
        let saved = get_termios(fd.as_raw_fd()).map_err(status_from_errno)?;
        let mut raw_t = saved;
        // SAFETY: `raw_t` is a valid termios.
        unsafe { libc::cfmakeraw(&raw mut raw_t) };
        raw_t.c_cflag |= libc::CLOCAL | libc::CREAD;
        raw_t.c_cc[libc::VMIN] = 0;
        raw_t.c_cc[libc::VTIME] = 0;
        // Like mstsc: 9600 8N1 until the server says otherwise.
        let _ = set_line_control(&mut raw_t, [0, 0, 8]);
        // SAFETY: valid termios and speed constant.
        unsafe {
            libc::cfsetispeed(&raw mut raw_t, libc::B9600);
            libc::cfsetospeed(&raw mut raw_t, libc::B9600);
        }
        set_termios(fd.as_raw_fd(), &raw_t).map_err(status_from_errno)?;
        let (wake_r, wake_w) = match pipe_pair() {
            Ok(p) => p,
            Err(_) => {
                let _ = set_termios(fd.as_raw_fd(), &saved);
                return Err(NtStatus::INSUFFICIENT_RESOURCES);
            }
        };
        let io = Arc::new(PortIo {
            fd,
            state: Mutex::new(PortState {
                timeouts: DEFAULT_TIMEOUTS,
                wait_mask: 0,
                chars: [0, 0, 0, 0, 0x11, 0x13],
                handflow: [1, 0x40, 2048, 512],
                stop_code: 0,
                dtr: true,
                rts: true,
                rx_count: 0,
                tx_count: 0,
                saved: Some(saved),
            }),
            cmds: Mutex::new(VecDeque::new()),
            wake_r,
            wake_w,
            pending: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            out,
        });
        let mut worker = Worker::new(Arc::clone(&io));
        let spawned = std::thread::Builder::new()
            .name(format!("serial-{}", port.name.to_ascii_lowercase()))
            .spawn(move || {
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run()));
                if ran.is_err() {
                    warn!("serial worker panicked; failing its requests");
                    worker.die();
                    restore_tty(&worker.io);
                }
            });
        let thread = match spawned {
            Ok(t) => t,
            Err(_) => {
                restore_tty(&io);
                return Err(NtStatus::INSUFFICIENT_RESOURCES);
            }
        };
        info!(port = %port.name, path = %port.path.display(), file_id, "serial port opened");
        self.next_file = self.next_file.wrapping_add(1).max(1);
        port.open = Some(OpenPort {
            file_id,
            io: Some(io),
            thread: Some(thread),
        });
        Ok(file_id)
    }

    /// Handle one port IRP (see the module docs for what runs where).
    pub fn handle(&mut self, req: PortIoRequest) -> PduResult<Vec<SvcMessage>> {
        let hdr = req.device_io_request().clone();
        let fail =
            |req: &PortIoRequest, s: NtStatus| vec![SvcMessage::from(req.failure_response(s))];
        if !self.ports.contains_key(&hdr.device_id) {
            warn!(
                device_id = hdr.device_id,
                "IRP for an unknown serial port; completing with an error"
            );
            return Ok(fail(&req, NtStatus::INVALID_HANDLE));
        }
        if let PortIoRequest::Create(_) = &req {
            return Ok(match self.open_port(hdr.device_id) {
                Ok(file_id) => vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(
                    DeviceCreateResponse {
                        device_io_reply: DeviceIoResponse::new(hdr, NtStatus::SUCCESS),
                        file_id,
                        information: Information::FILE_OPENED,
                    },
                ))],
                Err(s) => fail(&req, s),
            });
        }
        let Some(port) = self.ports.get_mut(&hdr.device_id) else {
            return Ok(fail(&req, NtStatus::INVALID_HANDLE));
        };
        if let PortIoRequest::Close(_) = &req {
            let mut msgs = Vec::new();
            if let Some(mut open) = port.open.take() {
                if open.file_id != hdr.file_id {
                    let s = NtStatus::INVALID_HANDLE;
                    port.open = Some(open);
                    return Ok(fail(&req, s));
                }
                open.shutdown();
                // Cancelled completions must precede the close response.
                msgs.extend(self.out.take().into_iter().map(SvcMessage::from));
            }
            msgs.push(SvcMessage::from(RdpdrPdu::DeviceCloseResponse(
                DeviceCloseResponse {
                    device_io_response: DeviceIoResponse::new(hdr, NtStatus::SUCCESS),
                },
            )));
            return Ok(msgs);
        }
        let Some(io) = port
            .open
            .as_ref()
            .filter(|o| o.file_id == hdr.file_id)
            .and_then(|o| o.io.clone())
        else {
            return Ok(fail(&req, NtStatus::INVALID_HANDLE));
        };
        let full = || {
            let s = if io.dead.load(Ordering::Acquire) {
                status_device_not_connected()
            } else {
                NtStatus::INSUFFICIENT_RESOURCES
            };
            vec![SvcMessage::from(req.failure_response(s))]
        };
        let queued = match &req {
            PortIoRequest::Read(r) => io.submit(Cmd::Read {
                hdr: hdr.clone(),
                len: usize::try_from(r.length).unwrap_or(usize::MAX),
            }),
            PortIoRequest::Write(w) => io.submit(Cmd::Write {
                hdr: hdr.clone(),
                data: w.write_data.clone(),
            }),
            PortIoRequest::FlushBuffers(_) => io.submit(Cmd::Flush { hdr: hdr.clone() }),
            PortIoRequest::DeviceControl(c) => {
                let code = c.request.io_control_code;
                let out_len = c.request.output_buffer_length;
                if let Err(s) = code.check_buffers(&c.input_buffer, out_len) {
                    return Ok(vec![SvcMessage::from(ctl_rsp(&hdr, s, Vec::new()))]);
                }
                return Ok(
                    match queued_ioctl(&io, &hdr, code, &c.input_buffer, out_len) {
                        Queued::Sent => Vec::new(),
                        Queued::Full => full(),
                        Queued::Inline(s, out) => vec![SvcMessage::from(ctl_rsp(&hdr, s, out))],
                    },
                );
            }
            PortIoRequest::Create(_) | PortIoRequest::Close(_) => true,
        };
        Ok(if queued { Vec::new() } else { full() })
    }
}

enum Queued {
    /// Handed to the worker; the answer arrives through `poll_deferred`.
    Sent,
    /// Too many requests outstanding.
    Full,
    /// Answered on the spot.
    Inline(NtStatus, Vec<u8>),
}

fn queued_ioctl(
    io: &Arc<PortIo>,
    hdr: &DeviceIoRequest,
    code: PortIoCtlCode,
    input: &[u8],
    out_len: u32,
) -> Queued {
    let sent = |ok: bool| if ok { Queued::Sent } else { Queued::Full };
    match code {
        PortIoCtlCode::IOCTL_SERIAL_WAIT_ON_MASK => {
            if lock(&io.state).wait_mask == 0 {
                return Queued::Inline(NtStatus::INVALID_PARAMETER, Vec::new());
            }
            sent(io.submit(Cmd::Wait { hdr: hdr.clone() }))
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_WAIT_MASK => {
            if input.len() < 4 {
                return Queued::Inline(NtStatus::BUFFER_TOO_SMALL, Vec::new());
            }
            let mask = u32_at(input, 0);
            if mask & !0x1FFF != 0 {
                return Queued::Inline(NtStatus::INVALID_PARAMETER, Vec::new());
            }
            lock(&io.state).wait_mask = mask;
            sent(io.submit_force(Cmd::SetMask {
                hdr: hdr.clone(),
                mask,
            }))
        }
        PortIoCtlCode::IOCTL_SERIAL_PURGE => {
            let flags = u32_at(input, 0);
            if flags == 0 || flags & !0x0F != 0 {
                return Queued::Inline(NtStatus::INVALID_PARAMETER, Vec::new());
            }
            sent(io.submit_force(Cmd::Purge {
                hdr: hdr.clone(),
                flags,
            }))
        }
        _ => {
            let (s, out) = ioctl_inline(io, code, input, out_len);
            Queued::Inline(s, out)
        }
    }
}

// ---------------------------------------------------------------------------------
// Inline IOCTLs
// ---------------------------------------------------------------------------------

fn line_control(t: &libc::termios, stop_code: u8) -> [u8; 3] {
    let word = match t.c_cflag & libc::CSIZE {
        libc::CS5 => 5,
        libc::CS6 => 6,
        libc::CS7 => 7,
        _ => 8,
    };
    let parity = if t.c_cflag & libc::PARENB == 0 {
        0
    } else {
        #[cfg(target_os = "linux")]
        let cms = t.c_cflag & libc::CMSPAR != 0;
        #[cfg(not(target_os = "linux"))]
        let cms = false;
        match (cms, t.c_cflag & libc::PARODD != 0) {
            (true, true) => 3,
            (true, false) => 4,
            (false, true) => 1,
            (false, false) => 2,
        }
    };
    let stop = if t.c_cflag & libc::CSTOPB == 0 {
        0
    } else if word == 5 && stop_code == 1 {
        1
    } else {
        2
    };
    [stop, parity, word]
}

fn set_line_control(t: &mut libc::termios, lc: [u8; 3]) -> Result<(), NtStatus> {
    let [stop, parity, word] = lc;
    let size = match word {
        5 => libc::CS5,
        6 => libc::CS6,
        7 => libc::CS7,
        8 => libc::CS8,
        _ => return Err(NtStatus::INVALID_PARAMETER),
    };
    t.c_cflag &= !(libc::CSIZE | libc::CSTOPB | libc::PARENB | libc::PARODD);
    #[cfg(target_os = "linux")]
    {
        t.c_cflag &= !libc::CMSPAR;
    }
    t.c_cflag |= size;
    match stop {
        0 => {}
        1 if word == 5 => t.c_cflag |= libc::CSTOPB,
        2 if word != 5 => t.c_cflag |= libc::CSTOPB,
        _ => return Err(NtStatus::INVALID_PARAMETER),
    }
    match parity {
        0 => {}
        1 => t.c_cflag |= libc::PARENB | libc::PARODD,
        2 => t.c_cflag |= libc::PARENB,
        #[cfg(target_os = "linux")]
        3 => t.c_cflag |= libc::PARENB | libc::PARODD | libc::CMSPAR,
        #[cfg(target_os = "linux")]
        4 => t.c_cflag |= libc::PARENB | libc::CMSPAR,
        _ => return Err(NtStatus::INVALID_PARAMETER),
    }
    if parity == 0 {
        t.c_iflag &= !(libc::INPCK | libc::IGNPAR);
    } else {
        t.c_iflag |= libc::INPCK;
    }
    Ok(())
}

fn apply_handflow(fd: RawFd, hf: [u32; 4]) -> NtStatus {
    let [ctl, flow, _, _] = hf;
    let cts = ctl & 0x08 != 0;
    let rts_handshake = flow & 0xC0 == 0x80;
    let r = modify_termios(fd, |t| {
        if cts || rts_handshake {
            t.c_cflag |= libc::CRTSCTS;
        } else {
            t.c_cflag &= !libc::CRTSCTS;
        }
        if flow & 0x01 != 0 {
            t.c_iflag |= libc::IXON;
        } else {
            t.c_iflag &= !libc::IXON;
        }
        if flow & 0x02 != 0 {
            t.c_iflag |= libc::IXOFF;
        } else {
            t.c_iflag &= !libc::IXOFF;
        }
        Ok(())
    });
    if r != NtStatus::SUCCESS {
        return r;
    }
    let dtr = modem_set(fd, libc::TIOCM_DTR, ctl & 0x03 != 0);
    if dtr != NtStatus::SUCCESS {
        return dtr;
    }
    // RTS: 0x40 (enable) and 0xC0 (toggle) assert it, handshake leaves it to the hardware.
    if flow & 0xC0 != 0x80 {
        return modem_set(fd, libc::TIOCM_RTS, flow & 0xC0 != 0);
    }
    NtStatus::SUCCESS
}

fn comm_prop() -> Vec<u8> {
    let mut v = Vec::with_capacity(64);
    v.extend(64u16.to_le_bytes()); // PacketLength
    v.extend(2u16.to_le_bytes()); // PacketVersion
    for x in [
        1u32,        // ServiceMask SP_SERIALCOMM
        0,           // Reserved1
        4096,        // MaxTxQueue
        4096,        // MaxRxQueue
        0x1000_0000, // MaxBaud BAUD_USER
        1,           // ProvSubType PST_RS232
        0xFF,        // ProvCapabilities
        0x7F,        // SettableParams
        0x1007_FFFF, // SettableBaud
    ] {
        v.extend(x.to_le_bytes());
    }
    v.extend(0x000Fu16.to_le_bytes()); // SettableData 5..8
    v.extend(0x1F07u16.to_le_bytes()); // StopParity: 1/1.5/2 stop, none/odd/even/mark/space
    for x in [4096u32, 4096, 0, 0] {
        v.extend(x.to_le_bytes()); // CurrentTx/Rx, ProvSpec1/2
    }
    v.resize(64, 0);
    v
}

fn ioctl_inline(
    io: &PortIo,
    code: PortIoCtlCode,
    input: &[u8],
    out_len: u32,
) -> (NtStatus, Vec<u8>) {
    use NtStatus as S;
    let fd = io.raw();
    let ok = |v: Vec<u8>| (S::SUCCESS, v);
    let simple = |s: S| (s, Vec::new());
    let need_in = |n: usize| input.len() >= n;
    let need_out = |n: usize| usize::try_from(out_len).unwrap_or(usize::MAX) >= n;
    let small = || (S::BUFFER_TOO_SMALL, Vec::new());
    match code {
        PortIoCtlCode::IOCTL_SERIAL_SET_BAUD_RATE => {
            if !need_in(4) {
                return small();
            }
            let baud = u32_at(input, 0);
            let Some(speed) = speed_for(baud) else {
                // Not a Bxxx constant: ask the driver for an arbitrary rate (TCSETS2 with
                // BOTHER) where the platform supports it.
                if baud == 0 || baud > 12_000_000 {
                    return simple(S::INVALID_PARAMETER);
                }
                return simple(match bother::set_speed(fd, baud) {
                    Ok(()) => S::SUCCESS,
                    Err(libc::ENOTTY | libc::EINVAL | libc::EOPNOTSUPP) => S::INVALID_PARAMETER,
                    Err(e) => status_from_errno(e),
                });
            };
            simple(modify_termios(fd, |t| {
                // SAFETY: valid termios and speed constant.
                let r = unsafe { libc::cfsetispeed(t, speed) | libc::cfsetospeed(t, speed) };
                if r == 0 {
                    Ok(())
                } else {
                    Err(S::INVALID_PARAMETER)
                }
            }))
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_BAUD_RATE => {
            if !need_out(4) {
                return small();
            }
            if let Some(b) = bother::get_speed(fd) {
                return ok(b.to_le_bytes().to_vec());
            }
            match get_termios(fd) {
                // SAFETY: valid termios.
                Ok(t) => ok(baud_for(unsafe { libc::cfgetospeed(&raw const t) })
                    .unwrap_or(0)
                    .to_le_bytes()
                    .to_vec()),
                Err(e) => simple(status_from_errno(e)),
            }
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_LINE_CONTROL => {
            if !need_in(3) {
                return small();
            }
            let lc = [input[0], input[1], input[2]];
            let s = modify_termios(fd, |t| set_line_control(t, lc));
            if s == S::SUCCESS {
                lock(&io.state).stop_code = lc[0];
            }
            simple(s)
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_LINE_CONTROL => {
            if !need_out(3) {
                return small();
            }
            match get_termios(fd) {
                Ok(t) => ok(line_control(&t, lock(&io.state).stop_code).to_vec()),
                Err(e) => simple(status_from_errno(e)),
            }
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_TIMEOUTS => {
            // `check_buffers` validated the size and the all-MAXULONG case.
            match SerialTimeouts::decode(&mut ReadCursor::new(input)) {
                Ok(t) => {
                    lock(&io.state).timeouts = t;
                    simple(S::SUCCESS)
                }
                Err(_) => small(),
            }
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_TIMEOUTS => {
            if !need_out(SerialTimeouts::SIZE) {
                return small();
            }
            let t = lock(&io.state).timeouts;
            encode_vec(&t).map_or_else(|_| simple(S::UNSUCCESSFUL), ok)
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_CHARS => {
            if !need_in(6) {
                return small();
            }
            let mut c = [0u8; 6];
            c.copy_from_slice(&input[..6]);
            let s = modify_termios(fd, |t| {
                t.c_cc[libc::VSTART] = c[4];
                t.c_cc[libc::VSTOP] = c[5];
                Ok(())
            });
            if s == S::SUCCESS {
                lock(&io.state).chars = c;
            }
            simple(s)
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_CHARS => {
            if !need_out(6) {
                return small();
            }
            ok(lock(&io.state).chars.to_vec())
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_HANDFLOW => {
            if !need_in(16) {
                return small();
            }
            let hf = [0, 4, 8, 12].map(|o| u32_at(input, o));
            // DTR_CONTROL value 3 does not exist.
            if hf[0] & 0x03 == 0x03 {
                return simple(S::INVALID_PARAMETER);
            }
            let s = apply_handflow(fd, hf);
            if s == S::SUCCESS {
                lock(&io.state).handflow = hf;
            }
            simple(s)
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_HANDFLOW => {
            if !need_out(16) {
                return small();
            }
            ok(lock(&io.state)
                .handflow
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect())
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_BREAK_ON | PortIoCtlCode::IOCTL_SERIAL_SET_BREAK_OFF => {
            let req = if code == PortIoCtlCode::IOCTL_SERIAL_SET_BREAK_ON {
                libc::TIOCSBRK
            } else {
                libc::TIOCCBRK
            };
            // SAFETY: break ioctls take no argument.
            if unsafe { libc::ioctl(fd, req as _) } == 0 {
                simple(S::SUCCESS)
            } else {
                simple(status_from_errno(errno()))
            }
        }
        PortIoCtlCode::IOCTL_SERIAL_IMMEDIATE_CHAR => {
            if !need_in(1) {
                return small();
            }
            // SAFETY: one byte from a valid slice.
            let n = unsafe { libc::write(fd, input.as_ptr().cast(), 1) };
            if n == 1 {
                simple(S::SUCCESS)
            } else if n < 0 && errno() == libc::EAGAIN {
                simple(S::INSUFFICIENT_RESOURCES)
            } else {
                simple(status_from_errno(errno()))
            }
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_DTR
        | PortIoCtlCode::IOCTL_SERIAL_CLR_DTR
        | PortIoCtlCode::IOCTL_SERIAL_SET_RTS
        | PortIoCtlCode::IOCTL_SERIAL_CLR_RTS => {
            let on = matches!(
                code,
                PortIoCtlCode::IOCTL_SERIAL_SET_DTR | PortIoCtlCode::IOCTL_SERIAL_SET_RTS
            );
            let dtr = matches!(
                code,
                PortIoCtlCode::IOCTL_SERIAL_SET_DTR | PortIoCtlCode::IOCTL_SERIAL_CLR_DTR
            );
            let s = modem_set(
                fd,
                if dtr {
                    libc::TIOCM_DTR
                } else {
                    libc::TIOCM_RTS
                },
                on,
            );
            if s == S::SUCCESS {
                let mut st = lock(&io.state);
                if dtr {
                    st.dtr = on;
                } else {
                    st.rts = on;
                }
            }
            simple(s)
        }
        PortIoCtlCode::IOCTL_SERIAL_RESET_DEVICE | PortIoCtlCode::IOCTL_SERIAL_SET_FIFO_CONTROL => {
            simple(S::SUCCESS)
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_QUEUE_SIZE => {
            if !need_in(8) {
                return small();
            }
            simple(S::SUCCESS)
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_XOFF | PortIoCtlCode::IOCTL_SERIAL_SET_XON => {
            let what = if code == PortIoCtlCode::IOCTL_SERIAL_SET_XOFF {
                libc::TCOOFF
            } else {
                libc::TCOON
            };
            // SAFETY: tcflow on our descriptor.
            if unsafe { libc::tcflow(fd, what) } == 0 {
                simple(S::SUCCESS)
            } else {
                simple(status_from_errno(errno()))
            }
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_WAIT_MASK => {
            if !need_out(4) {
                return small();
            }
            ok(lock(&io.state).wait_mask.to_le_bytes().to_vec())
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_MODEMSTATUS => {
            if !need_out(4) {
                return small();
            }
            let ms = modem_get(fd).unwrap_or(0);
            let mut v = 0u32;
            for (bit, out) in [
                (libc::TIOCM_CTS, 0x10),
                (libc::TIOCM_DSR, 0x20),
                (libc::TIOCM_RI, 0x40),
                (libc::TIOCM_CD, 0x80),
            ] {
                if ms & bit != 0 {
                    v |= out;
                }
            }
            ok(v.to_le_bytes().to_vec())
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_COMMSTATUS => {
            if !need_out(SerialStatus::SIZE) {
                return small();
            }
            let s = SerialStatus {
                errors: 0,
                hold_reasons: 0,
                amount_in_in_queue: u32::try_from(queue_len(fd, libc::FIONREAD)).unwrap_or(0),
                amount_in_out_queue: u32::try_from(queue_len(fd, libc::TIOCOUTQ)).unwrap_or(0),
                eof_received: 0,
                wait_for_immediate: 0,
            };
            encode_vec(&s).map_or_else(|_| simple(S::UNSUCCESSFUL), ok)
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_PROPERTIES => {
            if !need_out(64) {
                return small();
            }
            ok(comm_prop())
        }
        PortIoCtlCode::IOCTL_SERIAL_GET_DTRRTS | PortIoCtlCode::IOCTL_SERIAL_GET_MODEM_CONTROL => {
            if !need_out(4) {
                return small();
            }
            let (dtr, rts) = match modem_get(fd) {
                Some(ms) => (ms & libc::TIOCM_DTR != 0, ms & libc::TIOCM_RTS != 0),
                None => {
                    let s = lock(&io.state);
                    (s.dtr, s.rts)
                }
            };
            ok((u32::from(dtr) | (u32::from(rts) << 1))
                .to_le_bytes()
                .to_vec())
        }
        PortIoCtlCode::IOCTL_SERIAL_SET_MODEM_CONTROL => {
            if !need_in(4) {
                return small();
            }
            let v = u32_at(input, 0);
            let a = modem_set(fd, libc::TIOCM_DTR, v & 1 != 0);
            let b = modem_set(fd, libc::TIOCM_RTS, v & 2 != 0);
            let mut st = lock(&io.state);
            st.dtr = v & 1 != 0;
            st.rts = v & 2 != 0;
            simple(if a == S::SUCCESS { b } else { a })
        }
        PortIoCtlCode::IOCTL_SERIAL_CONFIG_SIZE => ok(0u32.to_le_bytes().to_vec()),
        PortIoCtlCode::IOCTL_SERIAL_GET_STATS => {
            if !need_out(24) {
                return small();
            }
            let s = lock(&io.state);
            ok([s.rx_count, s.tx_count, 0, 0, 0, 0]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect())
        }
        PortIoCtlCode::IOCTL_SERIAL_CLEAR_STATS => {
            let mut s = lock(&io.state);
            s.rx_count = 0;
            s.tx_count = 0;
            simple(S::SUCCESS)
        }
        // XOFF_COUNTER, LSRMST_INSERT, every IOCTL_PAR_*/IEEE1284 and unknown codes.
        _ => {
            debug!(?code, "serial IOCTL not supported");
            simple(S::NOT_SUPPORTED)
        }
    }
}
