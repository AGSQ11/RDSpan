# RDSpan architecture

## Goal

Feature parity with Windows Remote Desktop Connection (mstsc.exe) on Linux: the same
tabs and options, the same `.rdp` files, native GTK4 look, Wayland and X11.

## Decisions

- **Own engine on ironrdp-connector 0.12 / ironrdp-session 0.13, not ironrdp-client 0.1.**
  ironrdp-client has a Linux clipboard stub, a no-op rdpdr, TLS verification off, and
  version pins that block the Linux native backends (cliprdr-native, rdpdr-native).
- **GTK4 (min 4.12).** Native Wayland/X11, `inhibit_system_shortcuts` for Windows-key capture,
  native clipboard, HiDPI, file chooser portal.
- **rustls with `CertificateValidation::Strict` plus a trust callback.** The ironrdp-tls
  callback only works with rustls; trust decisions go to the UI as `TrustRequest`.
- **Message passing with dirty-rect pixel payloads.** No shared framebuffer mutex; the UI owns
  its surface and applies `FrameUpdate`s.
- **BGRX pixel format = cairo `Format::Rgb24`.** Frames paint without conversion.
- **GDK hardware keycode (evdev + 8) to RDP set-1 scancode table in core.** Layout independent,
  server applies its own layout.
- **libsecret for saved credentials, 0600 file fallback.** Works under GNOME/KDE keyrings.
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
| `data/` | `.desktop` file and shared-mime-info for `.rdp` |

Cargo features: `keyring` (default), `h264` (openh264 via libloading), `h264-bundled`
(openh264 built from source, needs NASM), `gateway-smartcard`, `usb`, `smartcard` (PC/SC smart card redirection).

## Feature parity matrix

| mstsc option / feature | Status |
|---|---|
| General: computer, user name, domain, save/open/save-as .rdp | Done (dialog + `rdpfile`) |
| Saved credentials, prompt for credentials | Done (`dialog` lookup/store off-thread, `credentials_dialog`, engine CredentialsRequest uses the same dialog) |
| NLA (CredSSP NTLM/Kerberos), TLS, certificate trust prompt | Planned |
| Display: size slider, full screen, colour depth, connection bar | Done in the dialog and `session/` (Ctrl+Alt+Break toggles full screen); pin state is kept in memory across reconnects |
| Dynamic resolution (displaycontrol), smart sizing | Planned |
| Multi-monitor, span, selected monitors | Planned |
| Local resources: remote audio playback | Done (engine/audio.rs): RDPSND static + AUDIO_PLAYBACK(_LOSSY)_DVC via cpal, quality mode sent. Limits: no AAC on Linux, PCM/ADPCM/G.711/Opus only; "play on remote computer" is sent as NOAUDIOPLAYBACK (connector lacks REMOTECONSOLEAUDIO) |
| Local resources: microphone (rdpeai) | Done (engine/audio.rs): AUDIO_INPUT DVC with cpal capture; no input device answers Open with a failure HRESULT |
| Keyboard (Windows key combinations, hook modes) | Planned |
| Clipboard (text, images; files later) | Done (`clipboard/`, attached per session when `redirect_clipboard`) |
| Drive redirection | Done (engine/rdpdr.rs): `*` = real mounts + home, explicit list, hot-plug of /media, /run/media, /mnt mounts; one native backend per drive behind a dispatching `RdpdrBackend`; symlinks inside a share are not followed, `..` refused; xrdp end-to-end check pending (see test notes) |
| Printer redirection (CUPS) | Done (engine/rdpdr.rs): `lpstat -e`/`-d`, one PostScript queue per CUPS destination (default marked), jobs via `lp -d`; nothing when cupsd is unreachable; no raw/other drivers |
| Smart card redirection (MS-RDPESC, "Smart cards or Windows Hello for Business") | Implemented in `engine/scard.rs` behind feature `smartcard` (libpcsclite via the `pcsc` crate; needs `pcscd` at runtime, probed at connect time, no daemon means no device announced). All `SCARD_IOCTL_*` are answered; blocking calls (GetStatusChange, Transmit, Connect, transactions) run on worker threads and complete through `poll_deferred_messages`. Verified with an in-memory fake (real PDUs) and live against `pcscd` with zero readers (`tests/scard_live.rs`, `RDSPAN_TEST_PCSC=1`); never tried with a physical reader or a real Windows server. Out of scope: smart card **logon at connect time** (NLA with a certificate needs the connector's `Credentials::SmartCard` with an in-memory private key, which PC/SC cannot export); `LocateCards` by card name (no card database), reader/group administration calls (unsupported) |
| Serial / COM ports | Not implemented: rdpdr offers `RdpdrPort`/`Rdpdr::with_port` PDUs only; the native crate has no Linux port handler (Windows only) |
| Camera redirection | Planned (needs our own V4L2 backend) |
| USB redirection (RDPEUSB) | Planned (feature `usb`, nusb) |
| WebAuthn redirection | Planned |
| Location redirection | Planned |
| Experience: performance flags, connection type, bitmap cache, compression | Planned |
| Auto-reconnect | Done (engine backoff; the Reconnect button in the disconnect dialog respawns an engine with the same settings, `connect.rs`) |
| Advanced: server authentication level | Planned |
| RD Gateway (HTTPS WebSocket/HTTP, RPC-over-HTTP) | Implemented in `engine/gateway.rs` (policy, strict TLS + trust prompt, KDC proxy via gateway); verified against an in-process mock only, no live gateway; smart card logon and the consent notice UI are missing |
| KDC proxy | `kdcproxyname` and `rdgiskdcproxy` feed the CredSSP Kerberos config (untested live) |
| Entra ID (RDSAAD) authentication | Planned |
| RemoteApp | Planned (needs our own RAIL client state machine) |
| H.264 / AVC420 + AVC444 (EGFX) | Done behind `h264`/`h264-bundled` (`engine/h264.rs`); off without a decoder, `RDSPAN_H264=0` forces off |
| RemoteFX, RemoteFX Progressive, Planar, ClearCodec (EGFX, no H.264) | Done (decoded by ironrdp-egfx/session) |
| Load balance info / redirection | Planned |
| Administrative session, public mode, restricted admin, remote guard | Planned |
| CLI (`/v /f /w /h /multimon /span /admin /public /edit`) | Scaffolded |

## Known Linux gaps

- EGFX needs a Windows 10/11 or Server 2016+ host; xrdp never opens the channel and uses the classic
  bitmap path. Not testable here (no Windows host). `RDSPAN_EGFX=0` disables EGFX.
- Decode errors inside EGFX only drop that surface update (logged), the session continues.
- Official Cisco libopenh264 2.6.0/2.7.0 only (SHA-256 checked); see `engine/h264.rs` docs.
- H.264 needs openh264: either dlopen of Cisco's binary (`h264`) or a bundled build
  (`h264-bundled`). ironrdp-egfx-native is Windows only.
- Smart card: ironrdp-rdpdr-native has no Linux scard handler; `engine/scard.rs` is our PC/SC backend (pcsc crate, `PcscApi` trait with real and fake implementations).
- Camera: ironrdp-rdpecam-native is Windows only; we write a V4L2 backend against `CameraBackend`.
- Serial ports: no backend.
- RemoteApp: IronRDP has RAIL PDUs only; we write the client state machine.
- NSCodec is not decoded; it must not be advertised.

## Test strategy

Unit tests in `rdspan-core`. Integration: loopback against a local xrdp server (set up
separately) and against `ironrdp-server`. GUI smoke test under `xvfb-run`.
