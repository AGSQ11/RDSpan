//! Opt-in key trace for diagnosing keyboard reports (`RDSPAN_KEY_TRACE=1`).
//!
//! Off by default: without the variable nothing here logs at any level, because a key trace
//! reveals typed passwords. The variable is read once. [`key`] and [`note`] check [`enabled`]
//! (a cached bool) themselves, so the invariant holds in one place; hot path call sites also
//! guard with it to skip building the arguments.

use std::fmt::Debug;
use std::sync::{Once, OnceLock};

use gtk4::gdk;
use gtk4::prelude::*;
use rdspan_core::engine::EngineCommand;

/// Tracing target of every key trace line (enabled explicitly in the log filter).
pub const TARGET: &str = "rdspan_key_trace";

const WARNING: &str = "RDSPAN_KEY_TRACE is on: every key you type is written to the log, \
including passwords. Do not share the log if you typed secrets.";

/// What `keycode` in the trace lines is: the Windows virtual-key code on Windows, the X11
/// keycode (evdev + 8) elsewhere.
const KEYCODE_KIND: &str = if cfg!(windows) {
    "windows virtual-key code"
} else {
    "x11 keycode (evdev+8)"
};

fn parse_flag(v: Option<&str>) -> bool {
    v == Some("1")
}

/// Whether the key trace is on. The environment is read on the first call only.
#[inline]
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_flag(std::env::var("RDSPAN_KEY_TRACE").ok().as_deref()))
}

/// Call once at startup: reads the variable and prints the one-time warning straight to
/// stderr (not through `tracing`, so it does not depend on a subscriber or the log filter).
/// Later calls do nothing.
pub fn init() {
    static ONCE: Once = Once::new();
    if enabled() {
        ONCE.call_once(|| eprintln!("rdspan: warning: {WARNING}"));
    }
}

/// One line with the GDK backend, the detected keyboard layout and the shortcut inhibit
/// state. Needs an initialised GTK; only the first call logs.
pub fn startup_line() {
    static ONCE: Once = Once::new();
    if !enabled() {
        return;
    }
    ONCE.call_once(|| {
        let backend = match gdk::Display::default() {
            Some(d) => match d.type_().name() {
                "GdkX11Display" => "X11",
                "GdkWaylandDisplay" => "Wayland",
                "GdkWin32Display" => "Win32",
                other => other,
            }
            .to_string(),
            None => "none".into(),
        };
        let klid = rdspan_core::keymap::detect_keyboard_layout();
        tracing::info!(
            target: "rdspan_key_trace",
            "startup: gdk_backend={backend} keycode_is={KEYCODE_KIND} \
             keyboard_layout_klid={klid:#010x} \
             shortcut_inhibit=per window (logged when it changes)"
        );
    });
}

/// One key event. `claimed` is the local shortcut that took the key, if any; `cmds` are the
/// engine commands produced.
pub fn key(
    dir: &str,
    keyval: gdk::Key,
    keycode: u32,
    state: gdk::ModifierType,
    claimed: Option<&dyn Debug>,
    cmds: &[EngineCommand],
) {
    if !enabled() {
        return;
    }
    let name = keyval.name();
    tracing::info!(
        target: "rdspan_key_trace",
        "key {dir}: keyval={} keycode={keycode} state={state:?} local_shortcut={claimed:?} cmd={cmds:?}",
        name.as_deref().unwrap_or("?"),
    );
}

/// A free-form trace line (focus, ReleaseAllKeys, inhibit state).
pub fn note(msg: &str) {
    if !enabled() {
        return;
    }
    tracing::info!(target: "rdspan_key_trace", "{msg}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// With the trace off, `key` and `note` log nothing even at the most verbose filter.
    #[test]
    fn key_and_note_log_nothing_when_off() {
        if enabled() {
            return; // run with RDSPAN_KEY_TRACE=1: nothing to prove
        }
        let buf = Buf::default();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer({
                let b = buf.clone();
                move || b.clone()
            })
            .finish();
        tracing::subscriber::with_default(sub, || {
            key(
                "press",
                gdk::Key::a,
                38,
                gdk::ModifierType::empty(),
                None,
                &[],
            );
            note("focus");
        });
        assert!(buf.0.lock().unwrap().is_empty());
    }

    #[test]
    fn only_one_turns_it_on() {
        assert!(parse_flag(Some("1")));
        for v in [None, Some(""), Some("0"), Some("true"), Some("yes")] {
            assert!(!parse_flag(v));
        }
    }
}
