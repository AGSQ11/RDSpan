# Changelog

All notable changes to RDSpan are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- Windows: drive redirection through `ironrdp-rdpdr-native` (drive letters, folders, `*` and `DynamicDrives` with hot plug). Implemented and compiled; the pure parts (setting parser, drive naming, folder-check and poll-ticker logic in `engine::devices`) are unit tested on Linux, while the Win32 glue in `rdpdr_windows.rs` is only compile-checked; not verified on a real Windows host (checklist in docs/TESTPLAN.md section 5.6). The log lines `redirecting drive` and `server accepted redirected drive` are written on Windows too.
- Windows drives: finished directory change notifications and waiting locks are now sent to the server (a poll every 200 ms collects them from the upstream backend), so remote Explorer refreshes on client-side changes. The poller stops with the connection.
- Windows: the Printers, Smart cards and Ports controls in Local Resources are greyed out with the tooltip "Not available in the Windows build yet"; saved values are not changed. There is no session banner. Linux is unchanged.
- `engine::devices`: platform-neutral drive naming, `drivestoredirect` classification, the unsupported-device list (`unsupported_devices()`, empty on Unix) and the folder check and poll helpers; these pure functions have unit tests, the Win32 glue has none.

### Fixed
- Drive names: a folder name whose DOS name cannot be changed by a `_2` suffix (`Q&A`, `Übungen`, `(archive)`, names starting with a non-ASCII character or a symbol) no longer ends up as `Q_10000` or `_100000` after up to about 100000 attempts; the counter now goes in front (`2_Q&A`) and the search is bounded. This also applies to Linux when two shares have such a name (for example two sticks called `Übungen`); names that were already unique are unchanged.
- `drivestoredirect` on Windows: `C:\\Users\me` is now refused like `C:\Users\\me` (empty path component); one trailing separator is still accepted, and `C:\\` is no longer read as the drive `C:`.
- Windows drives: a drive plugged in while the connection is being made (before the logon) is now announced after the logon, and a drive removed during that time is removed again; before, the hot-plug commands were dropped with the other internal commands queued while connecting. One failing drive in that catch-up no longer discards the announcements of the others. The Linux mount watcher has the same gap and is unchanged.
- Non-Unix, non-Windows targets now stop with a readable `compile_error!` in `engine/mod.rs`.

### Changed
- The Windows RDPDR stub (`rdpdr_stub.rs`) is replaced by `rdpdr_windows.rs`; its claim that the native backend is Unix only was wrong.
- Windows drives: the hot-plug watcher and queued commands hold only a weak connection token, so a watcher stuck on a dead network drive no longer keeps the old poller running.
- Windows drives: when the 5 s folder check times out only the folders are dropped; drive letters, `*` and `DynamicDrives` stay. Skipped folders are logged with their path. The drive watcher is stopped on a plain thread so a dead network drive cannot stall the async runtime.

### Known issues
- Printers, serial ports and smart cards are not implemented in RDSpan on Windows yet (upstream supports them).
- Windows drive redirection is compiled and partly unit tested (pure logic only, see Added), not verified on a real Windows host. A folder entry is redirected only if it is an absolute `X:\folder` path (UNC paths such as `\\server\share`, `\\?\` and `\\.\` paths, relative paths and drive-relative paths such as `C:docs` are refused), with no `.`, `..` or empty component, no stream or wildcard syntax (`:`, `*`, `?`) or other character Windows forbids in names (`<`, `>`, `"`, `|`, control characters), and no component ending in a space or a dot; it must name an existing directory, have no reparse point (symbolic link, junction, volume mount folder, the Windows 11 `OneDrive` folder) in the path, and fit the limit of 16 folders. Anything else is skipped with a log line (`drive entry not usable` for the syntax rules, `drive folder skipped` after the file system check, `folder limit reached` beyond 16) and drive letters keep working, so `drivestoredirect:s:\\server\share\docs` is refused, not shared. Upstream refuses reparse points in any part of the path on every access, hence the up-front check. Folders inside the Windows 11 `OneDrive` folder are expected to be skipped this way; not yet verified on Windows 11.

## [1.1.1] - 2026-12-03

v1.1.0 was tagged, but no release was published because its release build failed on Windows and aarch64. This is the first release that carries the Windows fixes.

### Added
- Opt-in key trace: `RDSPAN_KEY_TRACE=1` logs one line per key event (keyval, keycode, modifier state, command sent), focus changes and the GDK backend and layout at startup. It is off by default and prints a warning when on, because the trace contains typed passwords. Log output now goes to stderr.
- `SECURITY.md`, `CONTRIBUTING.md` and `CREDITS.md`.
- Hero banner (`assets/rdspan-readme-hero.svg`) and 15 retaken screenshots, with `scripts/screenshots.sh` to capture them again.
- Screenshot entries in the AppStream metainfo.

### Changed
- README is reorganized (hero banner, new layout, captions that match the retaken screenshots).
- Screenshots moved from `docs/screenshots/` to the top-level `screenshots/`.
- Release file name examples use 1.1.1.
- SECURITY.md and README state what the Windows build does with saved passwords (a base64 file under `%APPDATA%\rdspan`, no ACL set by RDSpan); README lists `scripts/screenshots.sh`, the numpad Enter known issue and refreshed code statistics.

### Fixed
- Windows build: the screenshot module used Unix-only APIs (`libc`, `std::os::unix`) without cfg gates. Unix behavior is unchanged; other targets use portable std.
- Linux aarch64 package build: tool downloads in `scripts/package-linux.sh` now retry 5 times on all errors. The sha256 check is unchanged.
- Keyboard on Windows: GDK reports the Windows virtual-key code there, but it was read as an X11 keycode, so Ctrl typed "8", B did nothing and Backspace did nothing. Virtual-key codes now map to RDP scancodes (modifiers with left and right, Windows keys, navigation and numpad keys from a fixed table; letters, digits and punctuation through `MapVirtualKeyW` so non-US layouts send the physical key). The mstsc local shortcuts compare virtual-key codes on Windows, so Ctrl+Alt+F4, Alt+F1 or Ctrl+Alt+V no longer trigger them. The key trace names the keycode kind.
- Keyboard on Windows, remaining gaps: Ctrl+Alt+Pause (full screen) is handled, where Ctrl+Pause arrives as `VK_CANCEL`; numpad 5 with NumLock off (`VK_CLEAR`) is mapped; a layout lookup that gives a scancode above 0x7F falls back to Unicode; a key whose virtual-key code changes between press and release (numpad 7 released as Home after Shift went down) is meant to be released on the remote (unit tested only), and the alias applies only to numpad and navigation keys so left and right Ctrl or Alt are not mixed up; Print Screen, for which Windows delivers only the key-up, is sent as a press and release. Both the session and RemoteApp windows use these paths.
- Key trace: the password warning is printed once, straight to stderr, when `RDSPAN_KEY_TRACE=1` (it no longer depends on the log subscriber), and `key` and `note` check the switch themselves so nothing is logged without it.
- `scripts/screenshots.sh`: no longer creates directories on the host (demo drives are fixture directories under a tmpfs in the private mount namespace), waits for an old Xvfb to exit, and stops with a clear message when the SAM file or `freerdp-shadow-cli3` is missing.

### Known issues
- Windows: input lag was reported and is not diagnosed yet. Candidates are the GTK renderer and a missing OpenH264 DLL in the Windows package.
- Windows: AltGr and Japanese and Korean keys are not handled.
- Windows: the numpad Enter key is sent as Enter.
- Nothing in the Windows keyboard work is verified on a real Windows host.

## [1.1.0] - 2026-12-01

v1.1.0 was tagged, but its release build failed on Windows and aarch64, so no release was published. 1.1.1 supersedes it.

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

[Unreleased]: https://github.com/agsq11/RDSpan/compare/v1.1.1...HEAD
[1.1.1]: https://github.com/agsq11/RDSpan/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/agsq11/RDSpan/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/agsq11/RDSpan/releases/tag/v1.0.0
