//! Shared helper for the env-gated xrdp tests: serializes them across processes.
#![allow(dead_code)]

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd as _;
use std::process::Command;
use std::time::{Duration, Instant};

const DIR: &str = "/home/user/testinfra";

/// Holds the exclusive cross-process lock on `/home/user/testinfra/.test-lock`
/// (released on drop) while the xrdp server is up.
pub struct XrdpGuard {
    _lock: File,
}

fn run_script(name: &str) {
    let out = Command::new(format!("{DIR}/{name}"))
        .output()
        .unwrap_or_else(|e| panic!("run {name}: {e}"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    eprintln!("{name}: {}", stdout.trim());
    assert!(out.status.success(), "{name} failed: {stdout}");
}

/// Open and take the exclusive cross-process lock (waits up to 10 minutes).
fn acquire_lock() -> File {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(format!("{DIR}/.test-lock"))
        .expect("open test lock");
    let end = Instant::now() + Duration::from_secs(600);
    loop {
        // SAFETY: valid open fd.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            break;
        }
        assert!(Instant::now() < end, "timed out waiting for xrdp test lock");
        std::thread::sleep(Duration::from_millis(500));
    }
    file
}

/// `None` (after printing "skipped") unless `RDSPAN_TEST_XRDP=1`. Otherwise waits up to
/// 10 minutes for the exclusive lock, ensures the server is up and returns the guard.
/// Bind it for the whole test: `let Some(_g) = common::xrdp_guard() else { return };`
pub fn xrdp_guard() -> Option<XrdpGuard> {
    if std::env::var("RDSPAN_TEST_XRDP").as_deref() != Ok("1") {
        eprintln!("skipped (set RDSPAN_TEST_XRDP=1 to run against the local xrdp server)");
        return None;
    }
    let file = acquire_lock();
    run_script("start-xrdp.sh");
    Some(XrdpGuard { _lock: file })
}

/// Holds the same lock as [`XrdpGuard`] (xrdp and shadow tests serialize) while the
/// FreeRDP shadow server (`start-shadow.sh`, 127.0.0.1:3390, NLA) is up.
pub struct ShadowGuard {
    _lock: File,
    custom: std::cell::Cell<bool>,
}

impl ShadowGuard {
    /// Restart the shadow server with extra `freerdp-shadow-cli3` switches (e.g.
    /// `"-gfx-rfx"`); the default configuration is restored when the guard drops.
    pub fn restart_with(&self, args: &str) {
        run_script("stop-shadow.sh");
        let out = Command::new(format!("{DIR}/start-shadow.sh"))
            .env("SHADOW_ARGS", args)
            .output()
            .expect("run start-shadow.sh");
        assert!(out.status.success(), "start-shadow.sh {args}: {out:?}");
        self.custom.set(true);
    }
}

impl Drop for ShadowGuard {
    fn drop(&mut self) {
        if self.custom.get() {
            let _ = Command::new(format!("{DIR}/stop-shadow.sh")).output();
            let _ = Command::new(format!("{DIR}/start-shadow.sh")).output();
        }
    }
}

/// `None` unless `RDSPAN_TEST_SHADOW=1`; otherwise lock, `start-shadow.sh`, guard.
pub fn shadow_guard() -> Option<ShadowGuard> {
    if std::env::var("RDSPAN_TEST_SHADOW").as_deref() != Ok("1") {
        eprintln!("skipped (set RDSPAN_TEST_SHADOW=1 to run against the FreeRDP shadow server)");
        return None;
    }
    let file = acquire_lock();
    run_script("start-shadow.sh");
    Some(ShadowGuard {
        _lock: file,
        custom: std::cell::Cell::new(false),
    })
}

impl XrdpGuard {
    /// Stop and start the server (kills sessions); only for tests that need it.
    pub fn restart(&self) {
        run_script("restart-xrdp.sh");
    }
}
