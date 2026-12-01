//! UI input commands to RDP input events.
//!
//! [`InputState`] wraps `ironrdp_input::Database` (which tracks pressed keys so that
//! repeats and focus loss behave) and handles the Pause key's E1 sequence, which the
//! database cannot express. [`to_slow_path`] converts fast-path events for servers
//! that did not announce fast-path input support.

use ironrdp_input::{
    Database, MouseButton as RdpMouseButton, MousePosition, Operation, Scancode, WheelRotations,
};
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags, SynchronizeFlags};
use ironrdp_pdu::input::scan_code::KeyboardFlags as SlowKeyboardFlags;
use ironrdp_pdu::input::sync::SyncToggleFlags;
use ironrdp_pdu::input::unicode::KeyboardFlags as SlowUnicodeFlags;
use ironrdp_pdu::input::{InputEvent, InputEventPdu, ScanCodePdu, SyncPdu, UnicodePdu};
use tracing::debug;

use super::{EngineCommand, MouseButton};
use crate::keymap::PAUSE_SCANCODE;

/// Input translation state for one connection.
pub struct InputState {
    db: Database,
}

impl Default for InputState {
    fn default() -> Self {
        Self::new()
    }
}

fn button(b: MouseButton) -> RdpMouseButton {
    match b {
        MouseButton::Left => RdpMouseButton::Left,
        MouseButton::Middle => RdpMouseButton::Middle,
        MouseButton::Right => RdpMouseButton::Right,
        MouseButton::X1 => RdpMouseButton::X1,
        MouseButton::X2 => RdpMouseButton::X2,
    }
}

/// Events for a Pause key press: `E1 1D 45` make followed by the break, sent as one
/// burst because the key has no auto-repeat or release of its own. This mirrors
/// FreeRDP's `input_send_keyboard_pause_event` (libfreerdp/core/input.c): Ctrl down
/// with the E1 prefix, 0x45 down, Ctrl up with the E1 prefix, 0x45 up.
pub fn pause_events() -> [FastPathInputEvent; 4] {
    [
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1, 0x1D),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x45),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE, 0x1D),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x45),
    ]
}

/// Ctrl+Break: Windows reports it as the extended scancode 0x46 (make and break).
pub fn ctrl_break_events() -> [FastPathInputEvent; 2] {
    [
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED, 0x46),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x46),
    ]
}

impl InputState {
    /// Fresh state with nothing pressed.
    pub fn new() -> Self {
        Self {
            db: Database::new(),
        }
    }

    /// Translate an input command; non-input commands yield no events.
    pub fn translate(&mut self, cmd: &EngineCommand) -> Vec<FastPathInputEvent> {
        match *cmd {
            EngineCommand::Key {
                scancode,
                extended,
                pressed,
            } => {
                if scancode == PAUSE_SCANCODE {
                    if !pressed {
                        return Vec::new();
                    }
                    let ctrl = self.db.is_key_pressed(Scancode::from_u8(false, 0x1D))
                        || self.db.is_key_pressed(Scancode::from_u8(true, 0x1D));
                    return if ctrl {
                        ctrl_break_events().to_vec()
                    } else {
                        pause_events().to_vec()
                    };
                }
                let Ok(code) = u8::try_from(scancode) else {
                    debug!(scancode, "ignoring out-of-range scancode");
                    return Vec::new();
                };
                let sc = Scancode::from_u8(extended, code);
                let op = if pressed {
                    Operation::KeyPressed(sc)
                } else {
                    Operation::KeyReleased(sc)
                };
                self.db.apply([op]).into_vec()
            }
            EngineCommand::Unicode { ch, pressed } => {
                let op = if pressed {
                    Operation::UnicodeKeyPressed(ch)
                } else {
                    Operation::UnicodeKeyReleased(ch)
                };
                self.db.apply([op]).into_vec()
            }
            EngineCommand::MouseMove { x, y } => self
                .db
                .apply([Operation::MouseMove(MousePosition { x, y })])
                .into_vec(),
            EngineCommand::MouseButton { button: b, pressed } => {
                let b = button(b);
                let op = if pressed {
                    Operation::MouseButtonPressed(b)
                } else {
                    Operation::MouseButtonReleased(b)
                };
                self.db.apply([op]).into_vec()
            }
            EngineCommand::Wheel { vertical, units } => self
                .db
                .apply([Operation::WheelRotations(WheelRotations {
                    is_vertical: vertical,
                    rotation_units: units,
                })])
                .into_vec(),
            EngineCommand::ReleaseAllKeys => self.db.release_all().into_vec(),
            EngineCommand::SyncLocks {
                scroll,
                num,
                caps,
                kana,
            } => {
                vec![ironrdp_input::synchronize_event(scroll, num, caps, kana)]
            }
            _ => Vec::new(),
        }
    }
}

/// Convert fast-path events to a slow-path Client Input Event PDU.
pub fn to_slow_path(events: &[FastPathInputEvent]) -> InputEventPdu {
    let mut out = Vec::with_capacity(events.len());
    for e in events {
        match e {
            FastPathInputEvent::KeyboardEvent(f, code) => {
                // Slow-path DOWN means "key was already down" (auto-repeat); a first
                // press carries no flag. The input database turns repeats into
                // release + press, so DOWN is never needed here.
                let mut flags = if f.contains(KeyboardFlags::RELEASE) {
                    SlowKeyboardFlags::RELEASE
                } else {
                    SlowKeyboardFlags::empty()
                };
                if f.contains(KeyboardFlags::EXTENDED) {
                    flags |= SlowKeyboardFlags::EXTENDED;
                }
                if f.contains(KeyboardFlags::EXTENDED1) {
                    flags |= SlowKeyboardFlags::EXTENDED_1;
                }
                out.push(InputEvent::ScanCode(ScanCodePdu {
                    flags,
                    key_code: u16::from(*code),
                }));
            }
            FastPathInputEvent::UnicodeKeyboardEvent(f, ch) => {
                let flags = if f.contains(KeyboardFlags::RELEASE) {
                    SlowUnicodeFlags::RELEASE
                } else {
                    SlowUnicodeFlags::empty()
                };
                out.push(InputEvent::Unicode(UnicodePdu {
                    flags,
                    unicode_code: *ch,
                }));
            }
            FastPathInputEvent::MouseEvent(m) => out.push(InputEvent::Mouse(*m)),
            FastPathInputEvent::MouseEventEx(m) => out.push(InputEvent::MouseX(*m)),
            FastPathInputEvent::MouseEventRel(m) => out.push(InputEvent::MouseRel(*m)),
            FastPathInputEvent::SyncEvent(f) => {
                let mut flags = SyncToggleFlags::empty();
                flags.set(
                    SyncToggleFlags::SCROLL_LOCK,
                    f.contains(SynchronizeFlags::SCROLL_LOCK),
                );
                flags.set(
                    SyncToggleFlags::NUM_LOCK,
                    f.contains(SynchronizeFlags::NUM_LOCK),
                );
                flags.set(
                    SyncToggleFlags::CAPS_LOCK,
                    f.contains(SynchronizeFlags::CAPS_LOCK),
                );
                flags.set(
                    SyncToggleFlags::KANA_LOCK,
                    f.contains(SynchronizeFlags::KANA_LOCK),
                );
                out.push(InputEvent::Sync(SyncPdu { flags }));
            }
            FastPathInputEvent::QoeEvent(_) => {}
        }
    }
    InputEventPdu(out)
}

/// Whether `cmd` is a keyboard/mouse/sync command handled by [`InputState::translate`].
pub fn is_input(cmd: &EngineCommand) -> bool {
    matches!(
        cmd,
        EngineCommand::Key { .. }
            | EngineCommand::Unicode { .. }
            | EngineCommand::MouseMove { .. }
            | EngineCommand::MouseButton { .. }
            | EngineCommand::Wheel { .. }
            | EngineCommand::ReleaseAllKeys
            | EngineCommand::SyncLocks { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(scancode: u16, extended: bool, pressed: bool) -> EngineCommand {
        EngineCommand::Key {
            scancode,
            extended,
            pressed,
        }
    }

    #[test]
    fn plain_key_press_release() {
        let mut s = InputState::new();
        let down = s.translate(&key(0x1E, false, true));
        assert_eq!(down.len(), 1);
        assert!(
            matches!(down[0], FastPathInputEvent::KeyboardEvent(f, 0x1E) if !f.contains(KeyboardFlags::RELEASE))
        );
        let up = s.translate(&key(0x1E, false, false));
        assert!(
            matches!(up[0], FastPathInputEvent::KeyboardEvent(f, 0x1E) if f.contains(KeyboardFlags::RELEASE))
        );
    }

    #[test]
    fn extended_flag_is_set() {
        let mut s = InputState::new();
        let down = s.translate(&key(0x1C, true, true));
        assert!(
            matches!(down[0], FastPathInputEvent::KeyboardEvent(f, 0x1C) if f.contains(KeyboardFlags::EXTENDED))
        );
    }

    #[test]
    fn pause_is_e1_burst_on_press_only() {
        let mut s = InputState::new();
        let down = s.translate(&key(PAUSE_SCANCODE, false, true));
        assert_eq!(down.len(), 4);
        assert!(
            matches!(down[0], FastPathInputEvent::KeyboardEvent(f, 0x1D) if f == KeyboardFlags::EXTENDED1)
        );
        assert!(matches!(down[1], FastPathInputEvent::KeyboardEvent(f, 0x45) if f.is_empty()));
        assert!(
            matches!(down[2], FastPathInputEvent::KeyboardEvent(f, 0x1D) if f == KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE)
        );
        assert!(
            matches!(down[3], FastPathInputEvent::KeyboardEvent(f, 0x45) if f == KeyboardFlags::RELEASE)
        );
        assert!(s.translate(&key(PAUSE_SCANCODE, false, false)).is_empty());
    }

    #[test]
    fn ctrl_pause_is_ctrl_break() {
        for ext in [false, true] {
            let mut s = InputState::new();
            s.translate(&key(0x1D, ext, true));
            let ev = s.translate(&key(PAUSE_SCANCODE, false, true));
            assert_eq!(ev.len(), 2, "ctrl ext={ext}");
            assert!(
                matches!(ev[0], FastPathInputEvent::KeyboardEvent(f, 0x46) if f == KeyboardFlags::EXTENDED)
            );
            assert!(
                matches!(ev[1], FastPathInputEvent::KeyboardEvent(f, 0x46) if f == KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE)
            );
            assert!(s.translate(&key(PAUSE_SCANCODE, false, false)).is_empty());
            s.translate(&key(0x1D, ext, false));
            assert_eq!(
                s.translate(&key(PAUSE_SCANCODE, false, true)).len(),
                4,
                "after ctrl release"
            );
        }
    }

    #[test]
    fn out_of_range_scancode_ignored() {
        let mut s = InputState::new();
        assert!(s.translate(&key(0x1234, false, true)).is_empty());
    }

    #[test]
    fn mouse_and_wheel() {
        let mut s = InputState::new();
        let mv = s.translate(&EngineCommand::MouseMove { x: 10, y: 20 });
        assert!(
            matches!(&mv[0], FastPathInputEvent::MouseEvent(m) if m.x_position == 10 && m.y_position == 20)
        );
        let b = s.translate(&EngineCommand::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        assert!(matches!(b[0], FastPathInputEvent::MouseEvent(_)));
        let x = s.translate(&EngineCommand::MouseButton {
            button: MouseButton::X1,
            pressed: true,
        });
        assert!(matches!(x[0], FastPathInputEvent::MouseEventEx(_)));
        let w = s.translate(&EngineCommand::Wheel {
            vertical: true,
            units: 120,
        });
        assert!(
            matches!(&w[0], FastPathInputEvent::MouseEvent(m) if m.number_of_wheel_rotation_units == 120)
        );
    }

    #[test]
    fn release_all_releases_pressed() {
        let mut s = InputState::new();
        s.translate(&key(0x1D, false, true));
        s.translate(&EngineCommand::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        let ev = s.translate(&EngineCommand::ReleaseAllKeys);
        assert_eq!(ev.len(), 2);
        assert!(s.translate(&EngineCommand::ReleaseAllKeys).is_empty());
    }

    #[test]
    fn unicode_and_sync() {
        let mut s = InputState::new();
        let u = s.translate(&EngineCommand::Unicode {
            ch: 'é',
            pressed: true,
        });
        assert!(matches!(
            u[0],
            FastPathInputEvent::UnicodeKeyboardEvent(_, 0xE9)
        ));
        let sy = s.translate(&EngineCommand::SyncLocks {
            scroll: false,
            num: true,
            caps: true,
            kana: false,
        });
        assert!(
            matches!(sy[0], FastPathInputEvent::SyncEvent(f) if f.contains(SynchronizeFlags::NUM_LOCK | SynchronizeFlags::CAPS_LOCK) && !f.contains(SynchronizeFlags::SCROLL_LOCK))
        );
    }

    #[test]
    fn non_input_yields_nothing() {
        let mut s = InputState::new();
        assert!(s.translate(&EngineCommand::RefreshScreen).is_empty());
        assert!(!is_input(&EngineCommand::Disconnect));
        assert!(is_input(&EngineCommand::Wheel {
            vertical: false,
            units: 1
        }));
    }

    #[test]
    fn slow_path_conversion() {
        let mut s = InputState::new();
        let mut ev = s.translate(&key(0x1C, true, true));
        ev.extend(s.translate(&key(0x1C, true, false)));
        ev.extend(pause_events());
        ev.extend(s.translate(&EngineCommand::MouseMove { x: 1, y: 2 }));
        ev.extend(s.translate(&EngineCommand::SyncLocks {
            scroll: true,
            num: false,
            caps: false,
            kana: false,
        }));
        let pdu = to_slow_path(&ev);
        assert_eq!(pdu.0.len(), ev.len());
        match &pdu.0[0] {
            InputEvent::ScanCode(p) => {
                assert_eq!(p.key_code, 0x1C);
                assert!(p.flags.contains(SlowKeyboardFlags::EXTENDED));
                assert!(
                    !p.flags.contains(SlowKeyboardFlags::DOWN),
                    "first press has no DOWN flag"
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        match &pdu.0[1] {
            InputEvent::ScanCode(p) => assert!(p.flags.contains(SlowKeyboardFlags::RELEASE)),
            other => panic!("unexpected {other:?}"),
        }
        match &pdu.0[2] {
            InputEvent::ScanCode(p) => assert!(p.flags.contains(SlowKeyboardFlags::EXTENDED_1)),
            other => panic!("unexpected {other:?}"),
        }
        assert!(
            matches!(pdu.0.last(), Some(InputEvent::Sync(p)) if p.flags.contains(SyncToggleFlags::SCROLL_LOCK))
        );
    }
}
