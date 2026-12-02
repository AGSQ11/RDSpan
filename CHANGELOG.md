# Changelog

All notable changes to RDSpan are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed
- Keyboard on Windows: GDK reports the Windows virtual-key code there, but it was read as an X11 keycode, so Ctrl typed "8", B did nothing and Backspace did nothing. Virtual-key codes now map to RDP scancodes (left and right Ctrl, Shift, Alt, Windows keys, navigation and numpad keys from a fixed table; letters, digits and punctuation through `MapVirtualKeyW` so non-US layouts send the physical key). The mstsc local shortcuts compare virtual-key codes on Windows, so Ctrl+Alt+F4, Alt+F1 or Ctrl+Alt+V no longer trigger them. The key trace names the keycode kind. Ctrl+Alt+Pause (full screen) works on Windows, where Ctrl+Pause arrives as `VK_CANCEL`; numpad 5 with NumLock off (`VK_CLEAR`) is mapped; a layout lookup that gives a scancode above 0x7F falls back to Unicode; a key whose virtual-key code changes between press and release (numpad 7 released as Home after Shift went down) no longer stays down on the remote; Print Screen, for which Windows delivers only the key-up, is sent as a press and release. Not verified on a real Windows host: AltGr, Japanese and Korean keys are not handled yet.

## [1.1.0] - 2026-12-01

### Added
- Time zone redirection like mstsc (Windows zone name, bias and DST rules); `RDSPAN_TIMEZONE` overrides it.
- Audio "play on remote computer" (`INFO_REMOTECONSOLEAUDIO`) through a patched, vendored `ironrdp-connector` (see `vendor/README.md`).
- mstsc key equivalents (Alt+Page Up/Down, Alt+Insert, Alt+Home, Ctrl+Alt+End) and screenshot shortcuts (Ctrl+Alt+numpad Plus/Minus).
- Serial port redirection (MS-RDPESP): `ttyS*`, `ttyUSB*`, `ttyACM*` as `COM1..`, `rdspan serialports` override (Linux only).
- Window title `<host> - Remote Desktop Connection` and `winposstr` window size and position.
- Public mode policy: no saved credentials, recent computers, "don't ask again" or `Default.rdp` updates.
- FreeRDP shadow-server test lane (`tests/shadow_loopback.rs`, `RDSPAN_TEST_SHADOW=1`) and `docs/TESTPLAN.md` for Windows hosts.
- Session demo flag for Wayland validation.

### Changed
- README, architecture matrix and review status now separate what is verified live from what is unit tested only.
- Release file name examples use 1.1.0.

### Fixed
- Channel data that arrives during a deactivation-reactivation (server resize) is processed instead of dropping the connection.
- During reactivation the engine keeps the picture when the desktop size is unchanged, handles disconnect, redirection, reconnect-cookie and pointer outputs instead of dropping them, and treats an MCS DisconnectProviderUltimatum as a clean server disconnect.
- Serial redirection fixes found in review (timeouts, `GET_PROPERTIES`, baud rates); time zone, audio and fidelity fixes from the same review.

### Verified
- NLA/CredSSP (NTLM) strict and loose, wrong-password path and trust prompt before CredSSP against FreeRDP 3.32 shadow.
- EGFX RemoteFX, Progressive, Planar and the classic fallback with pixel checks; server-driven resize; reconnect after a TCP cut.
- Wayland under sway (headless).

## [1.0.0] - 2026-12-01

### Added
- Initial release: GTK4 mstsc clone on IronRDP with the same tabs, options and `.rdp` files, on X11 and Wayland.
- NLA and TLS with certificate trust levels 0 to 3, saved credentials, consent dialog for files and links.
- Display (dynamic resolution, smart sizing, multi-monitor), RemoteFX, EGFX and H.264 through OpenH264.
- Clipboard (text, images, files), drives, printers, smart cards, USB (optional), audio playback and microphone.
- RD Gateway, KDC proxy, RemoteApp (RAIL), auto-reconnect, load balance redirection.
- AppImage, tarball and Windows zip release workflow.

[1.1.0]: https://github.com/agsq11/RDSpan/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/agsq11/RDSpan/releases/tag/v1.0.0
