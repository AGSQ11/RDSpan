# RDSpan architecture

## Goal

Feature parity with Windows Remote Desktop Connection (mstsc.exe) on Linux: the same
tabs and options, the same `.rdp` files, native GTK4 look, Wayland and X11.

## Decisions

- **Own engine on ironrdp-connector 0.12 / ironrdp-session 0.13, not ironrdp-client 0.1.**
  ironrdp-client has a Linux clipboard stub, a no-op rdpdr, TLS verification off, and
  version pins that block the Linux native backends (cliprdr-native, rdpdr-native).
- **GTK4 (min 4.6).** The code uses `MessageDialog` and `FileChooserNative` (deprecated since 4.10, `#[allow(deprecated)]` at the two helpers) instead of `AlertDialog`/`FileDialog`, so that the AppImage can be built on Ubuntu 22.04. Native Wayland/X11, `inhibit_system_shortcuts` for Windows-key capture,
  native clipboard, HiDPI, file chooser portal.
- **rustls with `CertificateValidation::Strict` plus a trust callback.** The ironrdp-tls
  callback only works with rustls; trust decisions go to the UI as `TrustRequest`.
- **Message passing with dirty-rect pixel payloads.** No shared framebuffer mutex; the UI owns
  its surface and applies `FrameUpdate`s.
- **BGRX pixel format = cairo `Format::Rgb24`.** Frames paint without conversion.
- **GDK hardware keycode (evdev + 8) to RDP set-1 scancode table in core.** Layout independent,
  server applies its own layout.
- **libsecret for saved credentials, 0600 base64 file fallback (not encrypted; the credentials prompt says which is used).** Works under GNOME/KDE keyrings.
- **`.rdp` files** are read as UTF-16LE with BOM or UTF-8, written as UTF-16LE with BOM and CRLF
  like mstsc.

## Threading model

GTK main thread owns all widgets. One tokio runtime thread per session runs the engine.
Communication is only through `EngineHandle`: UnboundedSender<EngineCommand> (UI to engine) and
UnboundedReceiver<EngineEvent> (engine to UI), drained on the GTK main loop.

## Crate map

| Crate | Role |
|---|---|
| `crates/rdspan-core` | No GTK ever. `settings` (all mstsc/.rdp options), `engine` (UI contract, later the engine), `rdpfile`, `keymap`, `trust`, `credentials` |
| `crates/rdspan` | GTK4 binary: CLI (`CliArgs`), application, dialog, session window |
| `data/` | `.desktop` file, icons, shared-mime-info for `.rdp`, AppStream metainfo |

Cargo features: `keyring`, `h264` (openh264 via libloading) and `smartcard` (all three default), `h264-bundled`
(openh264 built from source, needs NASM), `gateway-smartcard`, `usb` (opt in).

## Feature parity matrix

| mstsc option / feature | Status |
|---|---|
| General: computer, user name, domain, save/open/save-as .rdp | Done (dialog + `rdpfile`) |
| Saved credentials, prompt for credentials | Done (`dialog` lookup/store off-thread, `credentials_dialog`, engine CredentialsRequest uses the same dialog) |
| NLA (CredSSP NTLM/Kerberos), TLS, certificate trust prompt | Done (`engine/connect.rs`): rustls strict validation plus trust store and prompt; server authentication levels 0 to 3; TLS verified against xrdp; NTLM CredSSP verified live against FreeRDP 3.32 shadow (`tests/shadow_loopback.rs`: strict and loose, wrong password, trust prompt before CredSSP); Kerberos and KDC proxy untested live; CredSSP not tried against a Windows host |
| Display: size slider, full screen, colour depth, connection bar | Done in the dialog and `session/` (Ctrl+Alt+Break toggles full screen); pin state is kept in memory across reconnects; window title `<host> - Remote Desktop Connection` and `winposstr` (`session/winpos.rs`) |
| Dynamic resolution (displaycontrol), smart sizing | Done (`session/`, `engine/session.rs` resize debounce). Server-driven resize (reactivation plus EGFX reset) verified live against FreeRDP shadow; a client-requested resize over Display Control is unit tested only (neither test server, FreeRDP shadow or xrdp 0.9.24, offers the channel) |
| Multi-monitor, span, selected monitors | Done in `session/monitors.rs`, one window per monitor; on Wayland the compositor decides window placement; no real multi-monitor hardware run |
| Local resources: remote audio playback | Done (engine/audio.rs): RDPSND static + AUDIO_PLAYBACK(_LOSSY)_DVC via cpal, quality mode sent. Limits: no AAC on Linux, PCM/ADPCM/G.711/Opus only; "play on remote computer" sends INFO_REMOTECONSOLEAUDIO with NOAUDIOPLAYBACK clear (vendored `ironrdp-connector` 0.12.0 + `Config::remote_console_audio`, see `vendor/README.md`); no local channel attached in that mode |
| Local resources: microphone (rdpeai) | Done (engine/audio.rs): AUDIO_INPUT DVC with cpal capture; no input device answers Open with a failure HRESULT; channel liveness tested against xrdp, audio content never verified |
| Time zone redirection | Done (`timezone.rs`, `engine/config.rs`): TS_TIME_ZONE_INFORMATION as mstsc sends it (Windows zone name from a CLDR-generated table, bias and DST rules from the system TZif file); `RDSPAN_TIMEZONE` overrides; unit tested, not checked against Windows |
| Keyboard (Windows key combinations, hook modes) | Partial (`session/input.rs`): shortcut inhibition through GTK; on Wayland it needs compositor support (verified under sway, not GNOME); mstsc key equivalents (Alt+PgUp/PgDn/Insert/Home, Ctrl+Alt+End) and screenshot shortcuts (`session/screenshot.rs`); `RDSPAN_KEYBOARD_LAYOUT` overrides the announced layout |
| Clipboard (text, images, files) | Done (`clipboard/`, attached per session when `redirect_clipboard`) |
| Drive redirection (Windows) | Implemented, not verified on a Windows host (`engine/rdpdr_windows.rs`, `engine/devices.rs`): `ironrdp-rdpdr-native` `WindowsRdpdrBackendFactory`; drive letters are device ids 1 to 26 (`with_logical_drives`), folders are `RedirectedDrive`s from id 27 (at most 16); `*` and `DynamicDrives` start a `LogicalDriveWatcher` (`WM_DEVICECHANGE` plus a 2 s `GetLogicalDrives` poll) whose arrivals and removals become `add_dynamic_drive` / `remove_drive`. The upstream backend finishes directory change notifications and waiting locks on worker threads and has no wake-up callback, so a per-connection thread (`spawn_deferred_poller`, 200 ms, `PollTicker` holds only a weak reference to the connection token) queues `Rdpdr::poll_deferred_messages`; it ends when the backend is dropped or the session receiver is gone (the session loop ends on `Disconnect`, not on the channel closing, so the senders held by the poller, the watcher and the Linux code do not keep it alive). The session loop drops internal commands queued while connecting, so on the first logon the backend queues a catch-up (`resync_command`, decisions in `devices::unannounced_drive_ids` and `devices::vanished_drive_ids`, per-drive results merged by `devices::merge_drive_results`) that announces selected, mapped drives it was not built with and removes built ones that are gone, each drive handled independently; the Linux mount watcher has the same gap and is unchanged. `prepare` validates each folder on a blocking thread under a 5 s deadline (a timeout drops only the folders, not drive letters): entries are first classified by `devices::classify_drive_entry` and the file system check follows (`check_folder`). A folder entry is redirected only if it is an absolute `X:\folder` path (UNC paths such as `\\server\share`, `\\?\` and `\\.\` paths, relative paths and drive-relative paths such as `C:docs` are refused), with no `.`, `..` or empty component, no stream or wildcard syntax (`:`, `*`, `?`) or other character Windows forbids in names (`<`, `>`, `"`, `|`, control characters), and no component ending in a space or a dot; it must name an existing directory, have no reparse point (symbolic link, junction, volume mount folder, the Windows 11 `OneDrive` folder) in the path, and fit the limit of 16 folders. Anything else is skipped with a log line (`drive entry not usable` for the syntax rules, `drive folder skipped` after the file system check, `folder limit reached` beyond 16) and drive letters keep working, so `drivestoredirect:s:\\server\share\docs` is refused, not shared. Upstream opens the whole root path with `OBJ_DONT_REPARSE` on every access, so a folder below a reparse point would be announced and then fail every request; skipped folders are kept with the reason. `RedirectedDrive::new` itself only parses the path. The hot-plug callback and the queued commands hold only a weak reference to the connection token; the watcher is dropped on a plain thread. Upstream resolves server paths one component at a time below the share root, rejects `..`, rooted, UNC and DOS device names and does not traverse reparse points; UNC roots are not supported. The parsing of `drivestoredirect`, drive naming, the folder-check logic (`reparse_ancestor`, `apply_folder_check`), `PollTicker` and the unsupported device list are pure and unit tested on Linux; the Win32 glue (`check_folder`, the watcher, the backend wiring) has no tests and is only compile-checked (`cargo check --target x86_64-pc-windows-gnu`). Printers, serial ports and smart cards are not implemented in RDSpan on Windows yet: `devices::unsupported_devices()` (empty on Unix) makes the GTK dialog grey out those controls with a tooltip, without `cfg` in the UI crate; `prepare` logs one `warn!` only for devices the settings request although they default to off |
| Drive redirection | Done (engine/rdpdr.rs): `*` = real mounts + home, explicit list, hot-plug of /media, /run/media, /mnt mounts; one native backend per drive behind a dispatching `RdpdrBackend`; symlinks inside a share are not followed, `..` refused; xrdp end-to-end check pending (see test notes) |
| Printer redirection (CUPS) | Done (engine/rdpdr.rs): `lpstat -e`/`-d`, one PostScript queue per CUPS destination (default marked), jobs via `lp -d`; nothing when cupsd is unreachable; no raw/other drivers |
| Smart card redirection (MS-RDPESC, "Smart cards or Windows Hello for Business") | Implemented in `engine/scard.rs` behind feature `smartcard` (libpcsclite via the `pcsc` crate; needs `pcscd` at runtime, probed at connect time, no daemon means no device announced). All `SCARD_IOCTL_*` are answered; blocking calls (GetStatusChange, Transmit, Connect, transactions) run on worker threads and complete through `poll_deferred_messages`. Verified with an in-memory fake (real PDUs) and live against `pcscd` with zero readers (`tests/scard_live.rs`, `RDSPAN_TEST_PCSC=1`); never tried with a physical reader or a real Windows server. Out of scope: smart card **logon at connect time** (NLA with a certificate needs the connector's `Credentials::SmartCard` with an in-memory private key, which PC/SC cannot export); `LocateCards` by card name (no card database), reader/group administration calls (unsupported) |
| Serial / COM ports (MS-RDPESP, "Ports") | Done for serial, parallel not supported (`engine/serial.rs`, wired in `engine/rdpdr.rs`). `/dev/ttyS*` (real UARTs only: sysfs `type` != 0), `/dev/ttyUSB*`, `/dev/ttyACM*`, at most 16, announced as `COM1..` (`ttyS<n>` = `COM<n+1>`, adapters take the next free numbers); override with the settings key `rdspan serialports` (`rdspan serialports:s:/dev/ttyUSB0=COM3;/dev/ttyS1=COM1` in an `.rdp` file; mstsc has no equivalent). One `poll(2)` worker thread per open port; reads honour `SERIAL_TIMEOUTS`; all `IOCTL_SERIAL_*` of MS-RDPESP are answered (XOFF_COUNTER, LSRMST_INSERT and `IOCTL_PAR_*` return `STATUS_NOT_SUPPORTED`). The user needs access to the device nodes (group `dialout` on Debian/Ubuntu, `uucp` on Arch/Fedora). Verified with pty pairs and real PDUs (`cargo test -p rdspan-core --lib serial`); xrdp has no serial channel, so there is no loopback check and it was never tried with a physical UART or a Windows server. Defaults mirror mstsc (9600 8N1; read interval 200 ms, read total constant 5 s, write total constant 60 s) and `GET_PROPERTIES` is a fixed approximation of what a 16550 reports; arbitrary baud rates go through `TCSETS2`/`BOTHER` on x86, ARM, RISC-V and LoongArch Linux. ModemManager can hold USB adapters open (udev `ID_MM_DEVICE_IGNORE=1` or stop it). Not implemented: `SERIAL_EV_RXFLAG`, line-status insertion, `GET_COMMSTATUS` hold reasons |
| Camera redirection | Not supported (needs our own V4L2 backend; the option is accepted and ignored) |
| USB redirection (RDPEUSB) | Implemented in `engine/usb.rs` behind feature `usb` (`ironrdp-rdpeusb-native`, nusb). Devices are chosen by `usbdevicestoredirect` (`*`, `USB\VID_xxxx&PID_yyyy`, instance IDs, `-` exclusions) plus FreeRDP `/usb` rules in `RDSPAN_USB`; nothing is registered when no rule selects a device. Backend events are applied on the session task through `WithStage` (completions, `ADD_VIRTUAL_CHANNEL`, channel close); stale events are dropped. Rule parsing is unit tested; not tried with a physical device or a real Windows server. Linux needs write access to `/dev/bus/usb` (udev rule); audio, HID, mass storage, hub and smart card classes stay local with `*`/`auto`; no isochronous transfers; no GUI control yet |
| WebAuthn redirection | Not supported |
| Location redirection | Not supported |
| Experience: performance flags, connection type, bitmap cache, compression | Performance flags, connection type, compression: Done (`engine/config.rs` `performance_flags`, dialog tab). Persistent bitmap cache and network/bandwidth autodetect: parsed and saved only, the engine ignores them |
| Auto-reconnect | Done (engine backoff; the Reconnect button in the disconnect dialog respawns an engine with the same settings, `connect.rs`); reconnect after a TCP cut verified live against FreeRDP shadow (normal NLA logon); the ARC cookie path has no live counterpart |
| Advanced: server authentication level | Done (`engine/connect.rs` `trust_outcome`) |
| RD Gateway (HTTPS WebSocket/HTTP, RPC-over-HTTP) | Implemented in `engine/gateway.rs` (policy, strict TLS + trust prompt, KDC proxy via gateway); verified against an in-process mock only, no live gateway; smart card logon and the consent notice UI are missing |
| KDC proxy | `kdcproxyname` and `rdgiskdcproxy` feed the CredSSP Kerberos config (untested live) |
| Entra ID (RDSAAD) authentication | Not supported |
| RemoteApp (RAIL) | Engine side in `engine/rail/` (own client state machine, unit and demo tested; no live server handshake observed, `tests/xrdp_rail.rs` does not pass); GUI side wired: `connect.rs` routes `remote_application_mode` to `session/remoteapp.rs`, which pumps engine events into `rail::RailManager` (one GTK window per remote window, shared desktop framebuffer), reuses the trust/credentials dialogs from `session/dialogs.rs` on a status anchor window (also the clipboard owner), and ends the session (Disconnect) when the last window closes. Checked under Xvfb with `rail_probe --demo`; not tried against a Windows host. Server placement is clamped to the monitors, windows capped at 256 |
| H.264 / AVC420 + AVC444 (EGFX) | Done behind `h264`/`h264-bundled` (`engine/h264.rs`); off without a decoder, `RDSPAN_H264=0` forces off |
| RemoteFX, RemoteFX Progressive, Planar, ClearCodec (EGFX, no H.264) | Done (decoded by ironrdp-egfx/session); RemoteFX, Progressive and Planar plus the classic fallback verified live against FreeRDP shadow with pixel checks; ClearCodec unit level only |
| Load balance info / redirection | Done (`engine/connect.rs`, up to `MAX_REDIRECTS` redirections) |
| Administrative session, public mode, restricted admin, remote guard | Administrative session: Done. Public mode: Done through `PersistencePolicy` (no saved credentials, recent computers, "don't ask again" or `Default.rdp` updates; no persistent bitmap cache exists to disable). Restricted admin and remote guard: stored in the settings and the `.rdp` file, the connector lacks the X.224 flags, so the engine only logs a warning |
| CLI (`/v /f /w /h /multimon /span /admin /public /restrictedAdmin /remoteGuard /prompt /edit /migrate /control /shadow /?`, file.rdp, `rdp://` URIs) | Done (`main.rs`, `uri.rs`, unit tested). `/migrate` exits 0 with a note; `/control` and `/shadow` exit 2 |
| "Unknown publisher" consent dialog (file or URI with redirections) | Done (`consent_dialog.rs`); "don't ask again" is stored as `trusted_rdp_hosts` in `state.json` |
| Packaging | `Makefile` (install/uninstall), `data/` (desktop file with `rdp:` handler, icons, MIME, AppStream), CI in `.github/workflows/ci.yml` |

## Known Linux gaps

- EGFX needs a Windows 10/11 or Server 2016+ host or FreeRDP; xrdp never opens the channel and uses the classic
  bitmap path. RemoteFX, Progressive and Planar are verified live against the FreeRDP 3.32 shadow server; H.264 is not (that build has no H.264), and no Windows host was available. `RDSPAN_EGFX=0` disables EGFX.
- Decode errors inside EGFX only drop that surface update (logged), the session continues.
- Official Cisco libopenh264 2.6.0/2.7.0 only (SHA-256 checked); see `engine/h264.rs` docs.
- H.264 needs openh264: either dlopen of Cisco's binary (`h264`) or a bundled build
  (`h264-bundled`). ironrdp-egfx-native is Windows only.
- Smart card: ironrdp-rdpdr-native has no Linux scard handler; `engine/scard.rs` is our PC/SC backend (pcsc crate, `PcscApi` trait with real and fake implementations).
- Camera: ironrdp-rdpecam-native is Windows only; we write a V4L2 backend against `CameraBackend`.
- Drives on Windows: `ironrdp-rdpdr-native` has a `cfg(windows)` backend (drives, printers, ports, smart card); only its drive part is used so far. The Linux-only note that used to sit in `rdpdr_stub.rs` was wrong.
- Serial ports: ironrdp-rdpdr-native has no Linux port handler; `engine/serial.rs` is our MS-RDPESP backend (termios, one poll thread per port). Parallel ports are not provided.
- RemoteApp: IronRDP has RAIL PDUs only; `engine/rail/` is our client state machine, untested on Windows.
- NSCodec is not decoded; it must not be advertised.

## Test strategy

Unit tests in `rdspan-core`. Integration: loopback against a local xrdp server (TLS, no NLA, no EGFX) and a FreeRDP 3.32 shadow server (NLA, EGFX; `tests/shadow_loopback.rs`, `RDSPAN_TEST_SHADOW=1`), both set up separately, and against `ironrdp-server`. GUI smoke test under `xvfb-run`.
