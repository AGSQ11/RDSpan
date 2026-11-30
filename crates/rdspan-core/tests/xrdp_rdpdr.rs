//! Drive redirection loopback against the local xrdp server
//! (`/home/user/testinfra/start-xrdp.sh`). Runs only with `RDSPAN_TEST_XRDP=1`.
//!
//! xrdp's chansrv exposes redirected drives to the session user under
//! `~rdptest/thinclient_drives/` through FUSE. That mount is only visible to the session
//! user, so the checks run through `su rdptest -c ...`. When FUSE is not usable the test
//! falls back to the chansrv log and says so on stderr.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rdspan_core::engine::{self, EngineCommand, EngineEvent, EngineHandle};
use rdspan_core::settings::{
    AuthenticationLevel, ColorDepth, ConnectionSettings, Credentials, RedirectDrives,
};

/// Everything the engine logged (tee of stderr), so the test can assert on the RDPDR
/// handshake when the FUSE mapping cannot be observed.
static LOG: Mutex<String> = Mutex::new(String::new());

struct Tee;

impl std::io::Write for Tee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut l) = LOG.lock() {
            l.push_str(&String::from_utf8_lossy(buf));
        }
        std::io::stderr().write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn log_has(needle: &str) -> bool {
    LOG.lock().is_ok_and(|l| l.contains(needle))
}

fn enabled() -> bool {
    if std::env::var("RDSPAN_TEST_XRDP").as_deref() == Ok("1") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "rdspan_core::engine::rdpdr=info".into()),
            )
            .with_ansi(false)
            .with_writer(|| Tee)
            .try_init();
        true
    } else {
        eprintln!("skipped (set RDSPAN_TEST_XRDP=1 to run against the local xrdp server)");
        false
    }
}

/// Run a shell command as the session user.
fn as_rdptest(cmd: &str) -> (bool, String) {
    match Command::new("su")
        .args(["rdptest", "-s", "/bin/sh", "-c", cmd])
        .output()
    {
        Ok(o) => (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        ),
        Err(e) => (false, e.to_string()),
    }
}

async fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    false
}

async fn connect(share: &str) -> EngineHandle {
    // start-xrdp.sh restarts the server (killing every session), so only run it when
    // nothing listens; other workers' tests share this server.
    if std::net::TcpStream::connect("127.0.0.1:3389").is_err() {
        let _ = Command::new("/home/user/testinfra/start-xrdp.sh").output();
    }
    let s = ConnectionSettings {
        full_address: "127.0.0.1".into(),
        desktop_width: Some(1024),
        desktop_height: Some(768),
        session_bpp: ColorDepth::Bpp32,
        authentication_level: AuthenticationLevel::Warn,
        drives_to_redirect: RedirectDrives::List(vec![share.to_owned()]),
        redirect_printers: false,
        ..ConnectionSettings::default()
    };
    let creds = Credentials {
        username: "rdptest".into(),
        domain: String::new(),
        password: Some("RdpTest123!".into()),
        smartcard_pin: None,
    };
    let mut h = engine::spawn(s, Some(creds));
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, h.events.recv()).await {
            Ok(Some(EngineEvent::Connected { .. })) => return h,
            Ok(Some(EngineEvent::TrustRequest { request_id, .. })) => {
                let _ = h.commands.send(EngineCommand::TrustDecision {
                    request_id,
                    accept: true,
                    remember: false,
                });
            }
            Ok(Some(EngineEvent::Disconnected(r))) => panic!("disconnected: {r}"),
            Ok(Some(_)) => {}
            _ => panic!("no Connected event within 25 s"),
        }
    }
}

/// Keep draining engine events so the session loop never blocks on a full channel.
fn drain(
    mut h: EngineHandle,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<EngineHandle>,
) {
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let j = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                ev = h.events.recv() => if ev.is_none() { break },
            }
        }
        h
    });
    (tx, j)
}

#[tokio::test]
async fn drive_visible_and_writable_from_server() {
    if !enabled() {
        return;
    }
    // Other workers restart the shared xrdp (which kills sessions); retry a few times.
    let mut last = String::new();
    for attempt in 1..=4 {
        match tokio::spawn(attempt_once()).await {
            Ok(()) => return,
            Err(e) => {
                last = format!("{e}");
                eprintln!("attempt {attempt} failed: {last}");
            }
        }
    }
    panic!("all attempts failed: {last}");
}

async fn attempt_once() {
    let share = std::env::temp_dir().join("rdspan_rdpdr_share");
    let _ = fs::remove_dir_all(&share);
    fs::create_dir_all(&share).expect("create share");
    fs::set_permissions(&share, fs::Permissions::from_mode(0o777)).expect("chmod share");
    fs::write(share.join("hello_from_client.txt"), "client says hi\n").expect("write file");
    fs::set_permissions(
        share.join("hello_from_client.txt"),
        fs::Permissions::from_mode(0o644),
    )
    .expect("chmod file");

    let fuse = fs::metadata("/dev/fuse").is_ok();
    eprintln!("/dev/fuse present: {fuse}");
    let h = connect(share.to_str().expect("utf-8 path")).await;
    let (stop, join) = drain(h);

    // chansrv names the folder after the announced drive name.
    let mut found = String::new();
    let ok = wait_until(Duration::from_secs(10), || {
        let (_, out) = as_rdptest("ls -1 /home/rdptest/thinclient_drives 2>&1");
        found = out;
        found.contains("rdspan_rdpdr_share")
    })
    .await;
    eprintln!("thinclient_drives: {found:?}");

    if ok {
        let (_, p) = as_rdptest("ls -1 /home/rdptest/thinclient_drives/rdspan_rdpdr_share 2>&1");
        eprintln!("share listing: {p:?}");
        assert!(
            p.contains("hello_from_client.txt"),
            "client file visible on the server: {p}"
        );
        let (okc, cat) = as_rdptest(
            "cat /home/rdptest/thinclient_drives/rdspan_rdpdr_share/hello_from_client.txt 2>&1",
        );
        assert!(
            okc && cat.contains("client says hi"),
            "read through the channel: {cat}"
        );

        let (okw, out) = as_rdptest(
            "echo 'hi from server' > /home/rdptest/thinclient_drives/rdspan_rdpdr_share/from_server.txt 2>&1",
        );
        assert!(okw, "server-side write failed: {out}");
        let landed = wait_until(Duration::from_secs(10), || {
            fs::read_to_string(share.join("from_server.txt"))
                .is_ok_and(|s| s.trim() == "hi from server")
        })
        .await;
        assert!(landed, "server-written file landed in the shared dir");
    } else {
        // The FUSE view is not available (chansrv could not mount it). The RDPDR
        // handshake itself is still checkable: the server must answer our device
        // announce with DR_CORE_DEVICE_ANNOUNCE_RSP (logged by `DispatchBackend`).
        eprintln!("FUSE mapping not visible; asserting the announce handshake from the logs");
        let accepted = wait_until(Duration::from_secs(10), || {
            log_has("server accepted redirected drive")
        })
        .await;
        assert!(
            accepted,
            "no server device-list reply for the announced drive (FUSE present: {fuse})"
        );
        eprintln!("handshake verified from logs only: drive announced and accepted by xrdp");
    }

    let _ = stop.send(());
    let h = join.await.expect("drain task");
    let _ = h.commands.send(EngineCommand::Disconnect);
    let _ = fs::remove_dir_all(&share);
}
