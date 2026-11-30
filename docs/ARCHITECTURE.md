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
(openh264 built from source, needs NASM), `gateway-smartcard`, `usb`, `smartcard` (pcsc dependency).

## Feature parity matrix

| mstsc option / feature | Status |
|---|---|
| General: computer, user name, domain, save/open/save-as .rdp | Planned |
| Saved credentials, prompt for credentials | Planned |
| NLA (CredSSP NTLM/Kerberos), TLS, certificate trust prompt | Planned |
| Display: size slider, full screen, colour depth, connection bar | Planned |
| Dynamic resolution (displaycontrol), smart sizing | Planned |
| Multi-monitor, span, selected monitors | Planned |
| Local resources: remote audio playback | Planned |
| Local resources: microphone (rdpeai) | Planned |
| Keyboard (Windows key combinations, hook modes) | Planned |
| Clipboard (text, images; files later) | Planned |
| Drive redirection | Planned |
| Printer redirection (CUPS) | Planned |
| Smart card redirection | Planned (needs our own PC/SC backend) |
| Serial / COM ports | Not possible on Linux (no backend in IronRDP; no port mapping) |
| Camera redirection | Planned (needs our own V4L2 backend) |
| USB redirection (RDPEUSB) | Planned (feature `usb`, nusb) |
| WebAuthn redirection | Planned |
| Location redirection | Planned |
| Experience: performance flags, connection type, bitmap cache, compression | Planned |
| Auto-reconnect | Planned |
| Advanced: server authentication level | Planned |
| RD Gateway (HTTPS, RPC-over-HTTP) | Planned |
| KDC proxy | Planned |
| Entra ID (RDSAAD) authentication | Planned |
| RemoteApp | Planned (needs our own RAIL client state machine) |
| H.264 / AVC (EGFX) | Planned (needs openh264) |
| Load balance info / redirection | Planned |
| Administrative session, public mode, restricted admin, remote guard | Planned |
| CLI (`/v /f /w /h /multimon /span /admin /public /edit`) | Scaffolded |

## Known Linux gaps

- H.264 needs openh264: either dlopen of Cisco's binary (`h264`) or a bundled build
  (`h264-bundled`). ironrdp-egfx-native is Windows only.
- Smart card: ironrdp-rdpdr-native has no Linux scard handler; we write a PC/SC backend (pcsc crate).
- Camera: ironrdp-rdpecam-native is Windows only; we write a V4L2 backend against `CameraBackend`.
- Serial ports: no backend.
- RemoteApp: IronRDP has RAIL PDUs only; we write the client state machine.
- NSCodec is not decoded; it must not be advertised.

## Test strategy

Unit tests in `rdspan-core`. Integration: loopback against a local xrdp server (set up
separately) and against `ironrdp-server`. GUI smoke test under `xvfb-run`.
