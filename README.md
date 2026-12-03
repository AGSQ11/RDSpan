<p align="center">
  <img src="assets/rdspan-readme-hero.svg" alt="RDSpan - a native Linux Remote Desktop Connection" width="100%">
</p>

<h1 align="center">RDSpan</h1>

<p align="center"><b>A native Linux clone of Windows Remote Desktop Connection.</b><br>Same tabs, same options, same <code>.rdp</code> files · GTK4 on X11 and Wayland</p>

RDSpan is a desktop client for Remote Desktop servers that looks and works like `mstsc.exe`, written in Rust on top of [IronRDP](https://github.com/Devolutions/IronRDP) and GTK4. It has the same tabs and options as the Windows dialog, reads and writes the same `.rdp` files, accepts mstsc command-line switches and uses no web view. A Windows build exists, but Linux is the focus.

<p align="center">
  <img src="screenshots/session-windowed.png" alt="RDSpan window titled srv-app01.corp.example - Remote Desktop Connection, showing a staged remote desktop with two terminals on a dark purple wallpaper" width="62%">
  <img src="screenshots/dialog-general.png" alt="The RDSpan connection dialog on its General tab, Adwaita dark theme, with computer srv-app01.corp.example and user name CORP\andrew" width="34%">
</p>
<p align="center"><sub>A windowed session and the General tab. The session is a real capture of RDSpan connected over NLA to a local FreeRDP 3.32 shadow server; the remote desktop is a staged demo (two terminals with sample text on an Xvfb display) and <code>srv-app01.corp.example</code> points at localhost. RDSpan has been tested against xrdp and the FreeRDP 3.32 shadow server only, never against a real Windows host (see <a href="#parity-with-mstsc">Parity with mstsc</a>). More in <a href="#screenshots">Screenshots</a>.</sub></p>

## Unreleased

- **Windows drive redirection (implemented, not verified on a real Windows host)**: the Windows build now redirects drive letters, folders, `*` and `DynamicDrives` through `ironrdp-rdpdr-native`. It compiles; the pure parts (setting parser, drive naming, folder-check and poll-ticker logic in `engine::devices`) are unit tested on Linux, while the Win32 glue in `rdpdr_windows.rs` is only compile-checked; it has never run on a Windows host; the checklist is [docs/TESTPLAN.md](docs/TESTPLAN.md) section 5.6.
- **Local Resources on Windows**: the Printers, Smart cards and Ports controls are greyed out with the tooltip "Not available in the Windows build yet" (their saved values are kept). There is no banner in the session.
- **Known issues**: printers, serial ports and smart cards are not implemented in RDSpan on Windows yet; Windows drives are untested on a real host. A folder entry is redirected only if it is an absolute `X:\folder` path (UNC paths such as `\\server\share`, `\\?\` and `\\.\` paths, relative paths and drive-relative paths such as `C:docs` are refused), with no `.`, `..` or empty component, no stream or wildcard syntax (`:`, `*`, `?`) or other character Windows forbids in names (`<`, `>`, `"`, `|`, control characters), and no component ending in a space or a dot; it must name an existing directory, have no reparse point (symbolic link, junction, volume mount folder, the Windows 11 `OneDrive` folder) in the path, and fit the limit of 16 folders. Anything else is skipped with a log line (`drive entry not usable` for the syntax rules, `drive folder skipped` after the file system check, `folder limit reached` beyond 16) and drive letters keep working, so `drivestoredirect:s:\\server\share\docs` is refused, not shared. This includes folders inside the `OneDrive` folder of Windows 11 and volume mount folders, so share a drive letter instead. Whether OneDrive folders behave this way on a real Windows 11 host is still to be verified.

## What's new in 1.1.1

- **First release with the Windows build and the keyboard fixes.** v1.1.0 was tagged, but no release was published because its release build failed on Windows and aarch64.
- **Windows keyboard fix**: virtual-key codes now map to RDP scancodes, the mstsc local shortcuts compare virtual-key codes, and Ctrl+Alt+Pause, the numpad and Print Screen are handled (not verified on a real Windows host).
- **Opt-in key trace**: `RDSPAN_KEY_TRACE=1` logs one line per key event to stderr. It records every key you type, passwords included, so do not share the log. See the [Environment variables](#environment-variables) table.
- **Screenshots and project documents**: the screenshots are retaken, and `SECURITY.md`, `CONTRIBUTING.md` and `CREDITS.md` are new.
- **Known issues**: Windows input lag is not diagnosed yet. AltGr and Japanese and Korean keys are not handled on Windows, and the numpad Enter key is sent as Enter. Nothing in the Windows keyboard work is verified on a real Windows host.

Every change is listed in [CHANGELOG.md](CHANGELOG.md).

## What's new in 1.1.0

- **Closer to mstsc**: time zone redirection (the Linux zone is sent as a Windows zone name with bias and DST rules; `RDSPAN_TIMEZONE` overrides it), audio "play on remote computer", the mstsc key equivalents (Alt+Page Up/Down, Alt+Insert, Alt+Home, Ctrl+Alt+End) and screenshot shortcuts (Ctrl+Alt+numpad Plus/Minus), the `<host> - Remote Desktop Connection` window title and `winposstr` window size and position. See [Keyboard shortcuts](#keyboard-shortcuts).
- **Serial ports** (MS-RDPESP): `ttyS*`, `ttyUSB*` and `ttyACM*` appear as `COM1..`, with an `rdspan serialports` override in the `.rdp` file (Linux only).
- **Public mode** policy: no saved credentials, recent computers, "don't ask again" or `Default.rdp` updates.
- **Fixes** for channel data that arrives during a server-driven resize and for the reactivation path (the picture is kept, disconnect, redirection and pointer outputs are handled), plus serial, time zone and audio fixes from review.
- **Verified live against the FreeRDP 3.32 shadow server**: NLA/CredSSP (NTLM) strict and loose, the wrong-password path and the trust prompt before CredSSP, EGFX RemoteFX, Progressive and Planar with pixel checks, server-driven resize and reconnect after a TCP cut. Wayland was checked under sway (headless). The new [docs/TESTPLAN.md](docs/TESTPLAN.md) lists what is still to be run against a Windows host.
- **Docs** now separate what is verified live from what is unit tested only.

Every change is listed in [CHANGELOG.md](CHANGELOG.md).

## Why RDSpan

I wanted mstsc on Linux, not another client with its own idea of what a connection is:

1. **The same dialog and the same files.** The tabs and options are the ones from Windows Remote Desktop Connection, and `.rdp` files are read and written the way mstsc does (UTF-16LE with a BOM and CRLF), so existing files and habits carry over.
2. **Native, with no web view.** GTK4 on X11 and Wayland, IronRDP as the protocol engine, the system keyring for saved passwords where there is one.
3. **Honest about what works.** The [parity table](#parity-with-mstsc) says for every option whether it is verified live, only unit tested, or not possible, and Done there means tested at least against xrdp, the FreeRDP shadow server or in unit tests.

There is a Windows build too, but it is newer and less tested; Linux is where the work goes.

## Features

| Area | What you get |
|---|---|
| **Dialog and files** | The mstsc tabs (General, Display, Local Resources, Experience, Advanced), `.rdp` files (save, save as, open, `Default.rdp`), a list of recent computers and saved credentials. User guide: [docs/USAGE.md](docs/USAGE.md). |
| **Command line** | mstsc switches (`/v:`, `/f`, `/w:`, `/h:`, `/multimon`, `/admin`, `/public`, `/edit`, `/prompt` and more) plus GNU long options, `.rdp` files and `rdp://` links. A second launch opens a window in the running instance. See [Command line](#command-line). |
| **Sign-in and trust** | NLA (CredSSP) and TLS, server authentication levels 0 to 3 with certificate pinning (like ssh `known_hosts`), a certificate prompt, a warning banner when the server falls back to TLS only, and the "unknown publisher" dialog for files and links that turn on redirection. |
| **Saved passwords** | The Secret Service (libsecret) when there is one; otherwise a 0600 file with base64-encoded, **not encrypted** passwords. On Windows always that file (`%APPDATA%\rdspan`, no ACL set by RDSpan). The credentials prompt says which. Public mode saves nothing. |
| **Display** | Window, full screen and multi-monitor sessions, colour depth, a connection bar, dynamic resolution and smart sizing, RemoteFX, Progressive, Planar and the classic bitmap path, and H.264 through EGFX when Cisco's OpenH264 is present. |
| **Input** | Windows key and shortcut capture (Wayland needs compositor support), mstsc key equivalents, screenshot shortcuts and a keyboard layout announced to the server. |
| **Local resources** | Clipboard (text, images and files both ways), drives, printers (CUPS), smart cards (PC/SC), serial ports, optional USB, audio playback, "play on remote computer" and microphone. On Windows only the clipboard, audio and drives are redirected (drives are implemented but not yet tried on a real Windows host); printers, smart cards and serial ports are not implemented in RDSpan on Windows yet (their controls are greyed out). |
| **Experience** | Connection type, wallpaper, themes, fonts and compression, time zone redirection, and auto-reconnect. |
| **Gateway and RemoteApp** | RD Gateway, KDC proxy, RemoteApp (RAIL, each remote program in its own local window) and load balance redirection. Gateway and RAIL are not tested against live servers. |
| **Sessions** | Administrative session, public mode, and `restrictedAdmin` and `remoteGuard`, which are kept in the file but refuse to connect. Shadowing is not possible. |

The detail, with the caveats, is in the table below.

## Parity with mstsc

Done = works and is tested at least against xrdp, the FreeRDP shadow server or in unit tests.
Partial = works with the stated limit. Not possible = no Linux path today.

| mstsc option | Status | Notes |
|---|---|---|
| General: computer, user, domain, save and open `.rdp` | Done | MRU list, saved credentials |
| Remember me, prompt for credentials | Done | libsecret, else a base64 file (not encrypted); the prompt says which |
| NLA (CredSSP), TLS, certificate prompt | Partial | TLS and the certificate prompt verified against xrdp. NTLM CredSSP verified live against FreeRDP 3.32 shadow (strict and loose, wrong password, trust prompt before CredSSP). Kerberos and the KDC proxy are untested live; never tried against Windows. Authentication levels 0 to 3. If the server falls back to TLS only, a warning banner appears. |
| Server authentication level | Done | Level 1 connects only to pinned certificates: an unknown one gets a "Pin it now?" prompt (Yes plus remember is the only way on); a changed one is refused |
| Display: size, full screen, colour depth, connection bar | Done | Ctrl+Alt+Break toggles full screen |
| Dynamic resolution, smart sizing | Done | Server-driven resize (reactivation, EGFX reset) verified live against FreeRDP shadow. Client-requested resize over Display Control is unit tested only: neither test server (FreeRDP shadow, xrdp 0.9.24) offers the channel, so the live tests only check that a queued request breaks nothing. |
| Time zone redirection | Done | Sends the Linux zone like mstsc (Windows zone name, bias, DST rules from the system TZif file); override with `RDSPAN_TIMEZONE`. Unit tested; not checked against a Windows host (see docs/TESTPLAN.md section 9). |
| Multiple monitors, span, selected monitors | Partial | One window per monitor; Wayland cannot place windows itself |
| Audio playback on this computer | Partial | PCM, ADPCM, G.711, Opus. No AAC. Only channel liveness is tested; audio content never verified. |
| Audio "play on remote computer" | Done | Sends `INFO_REMOTECONSOLEAUDIO` like mstsc (vendored `ironrdp-connector` patch, see `vendor/README.md`); no local channel |
| Microphone | Done | Channel liveness tested against xrdp; captured audio content never verified. |
| Keyboard: Windows key and shortcuts | Partial | mstsc key equivalents and screenshot shortcuts (see [Keyboard shortcuts](#keyboard-shortcuts)). Wayland needs compositor support for shortcut inhibit; verified under sway only |
| Clipboard: text, images, files | Done | Files both ways (`text/uri-list` and FileGroupDescriptorW); received files go to a private cache dir; caps: 2 GiB and 10 000 entries per paste, 30 s stall timeout. No live file paste test. |
| Drives | Done (Linux), Implemented, untested (Windows) | Linux: `*`, lists, hot plug of `/media`, `/run/media`, `/mnt`; symlinks not followed. Windows: drive letters (`C:\`), folders (`C:\Users\me\Docs`), `*` and `DynamicDrives` through `ironrdp-rdpdr-native`; reparse points (symlinks, junctions) are not followed; which folder entries are accepted is listed under Known issues above. Compiled; the pure parts (setting parser, drive naming, folder-check and poll-ticker logic in `engine::devices`) are unit tested on Linux, while the Win32 glue in `rdpdr_windows.rs` is only compile-checked: it has never run on a real Windows host (see docs/TESTPLAN.md section 5.6). |
| Printers | Partial (Linux only) | CUPS, PostScript queue only. No raw drivers. On Windows nothing is redirected; the Local Resources control is disabled with a tooltip (no session notice). |
| Smart cards (redirection) | Partial (Linux only) | PC/SC. Never tried with a physical reader or a Windows server. On Windows nothing is redirected; the Local Resources control is disabled with a tooltip (no session notice). |
| Smart card logon at connect time | Not possible | PC/SC cannot export the private key CredSSP needs |
| Serial ports ("Ports") | Done (serial only, Linux only; not implemented on Windows yet, the control is greyed out) | `/dev/ttyS*` (real UARTs), `ttyUSB*`, `ttyACM*` as `COM1..`; override with the `.rdp` line `rdspan serialports:s:/dev/ttyUSB0=COM3;...` (mstsc has no such key). The user must be in the `dialout` group (or `uucp`). Parallel ports are not supported. ModemManager can hold USB adapters open: stop it or set udev `ID_MM_DEVICE_IGNORE=1`. Defaults (9600 8N1, mstsc timeouts) and `GET_PROPERTIES` are approximations. Not tried with a Windows server. |
| Cameras (video capture) | Not possible | Windows only backend; no V4L2 backend yet |
| USB devices | Partial | Feature `usb`. Not tried with a Windows server. Needs `/dev/bus/usb` access. |
| WebAuthn, location | Not possible | Not implemented |
| Experience: connection type, wallpaper, themes, fonts, compression | Done | |
| Persistent bitmap caching, network and bandwidth autodetect | Not wired | Parsed and saved in the `.rdp` file; the engine ignores them |
| H.264 / AVC444 | Partial | Needs OpenH264; only EGFX hosts (Windows 10+, Server 2016+). xrdp never uses it. Verified only with the bundled decoder in a unit test; never against a live server (the FreeRDP shadow server is built without H.264). |
| RemoteFX, Progressive, planar, ClearCodec | Done | RemoteFX, RemoteFX Progressive and Planar over EGFX, and the classic bitmap fallback, verified live against FreeRDP shadow with pixel checks. ClearCodec is unit level only. |
| Auto-reconnect | Done | Reconnect after a cut TCP connection verified live (FreeRDP shadow, normal NLA logon). The auto-reconnect cookie path has no live counterpart: neither xrdp nor FreeRDP shadow sends a cookie. |
| Gateway (RD Gateway, KDC proxy) | Partial | Tested only against an in-process mock. No live gateway. No consent notice screen. |
| RemoteApp (RAIL) | Partial | Wired into the app: `remoteapplicationmode:i:1` opens no desktop window, each remote program window becomes a local window (`rail/`, `session/remoteapp.rs`); the session ends when the last window closes. Unit and demo tested; no live server handshake observed (the xrdp test does not pass). Window placement is clamped to the monitors (32 px stay visible), at most 256 windows, z-order applied only while an RDSpan window is active. |
| Entra ID sign-in | Not possible | Not implemented |
| Load balance info, redirection | Done | |
| Administrative session | Done | |
| Public mode (`/public`) | Done (except bitmap cache) | No saved credentials, no recent computers, no "don't ask again", no `Default.rdp` updates; the engine's bitmap cache is not persisted anyway |
| Restricted admin, remote guard | Refused | Settings kept in the `.rdp` file; connecting with either set shows a warning and refuses, because the password would otherwise be delegated; disable the option to connect |
| Shadowing (`/shadow`, `/control`) | Not possible | Prints a message, exit 2 |

Wayland notes: window placement, capturing the Windows key and some key combinations
depend on the compositor. Validated under sway (headless); GNOME-specific behaviour is untested. Use `RDSPAN_KEYBOARD_LAYOUT` if the keyboard layout is wrong.


## Screenshots

Every screenshot in this README is a real capture of the RDSpan application, and [`scripts/screenshots.sh`](scripts/screenshots.sh) reproduces all of them. The session shots show RDSpan connected over NLA to a local FreeRDP 3.32 shadow server, not a Windows host. The remote desktop is a staged demo (two terminals with sample text on an Xvfb display), the host name `srv-app01.corp.example` points at localhost, and the drive names in the devices dialog are demo mounts. Dialogs are in the Adwaita dark theme unless the caption says light.

### Connection dialog

<p align="center">
  <img src="screenshots/dialog-general.png" alt="Connection dialog, General tab, Adwaita dark: computer srv-app01.corp.example, user name CORP\andrew, Save, Save As and Open buttons" width="49%">
  <img src="screenshots/dialog-general-light.png" alt="The same General tab in the Adwaita light theme" width="49%">
</p>
<p align="center"><sub><b>General</b>: computer, user name, saved credentials and <code>.rdp</code> files. The real app in the Adwaita dark and light themes.</sub></p>

<p align="center">
  <img src="screenshots/dialog-compact.png" alt="Compact connection dialog with options hidden: only Logon settings, a Show Options button, Connect and Help" width="49%">
  <img src="screenshots/dialog-display.png" alt="Connection dialog, Display tab: size slider at Full Screen, all-monitors check box, Highest Quality (32 bit) colour depth and the connection bar option" width="49%">
</p>
<p align="center"><sub><b>Compact dialog</b> (options hidden) and the <b>Display</b> tab: size, multiple monitors and colour depth, in the Adwaita dark theme.</sub></p>

### Tabs and devices

<p align="center">
  <img src="screenshots/dialog-local-resources.png" alt="Connection dialog, Local Resources tab: remote audio settings, keyboard shortcut mode, Printers and Clipboard check boxes and a More button" width="49%">
  <img src="screenshots/dialog-experience.png" alt="Connection dialog, Experience tab: automatic connection quality detection, performance check boxes and reconnect" width="49%">
</p>
<p align="center"><sub><b>Local Resources</b> (remote audio, Windows key combinations, printers and clipboard, with <i>More</i> for smart cards, ports and drives) and <b>Experience</b> (connection speed presets and reconnect), in the Adwaita dark theme.</sub></p>

<p align="center">
  <img src="screenshots/dialog-advanced.png" alt="Connection dialog, Advanced tab: server authentication set to Warn me, and the Connect from anywhere gateway Settings button" width="49%">
  <img src="screenshots/local-devices.png" alt="Local devices and resources dialog listing smart cards, ports, three drives and plug-and-play devices with check boxes" width="49%">
</p>
<p align="center"><sub><b>Advanced</b> (server authentication and <i>Connect from anywhere</i>) and the <b>local devices and resources</b> chooser, in the Adwaita dark theme. The drive names (<code>/media/andrew/Backup</code>, <code>/mnt/data</code>) are demo mounts.</sub></p>

### Gateway and sign-in

<p align="center">
  <img src="screenshots/gateway-settings.png" alt="RD Gateway Server Settings dialog with a manually entered server rds-gw01.corp.example" width="49%">
  <img src="screenshots/credentials.png" alt="Enter your credentials prompt with user name CORP\andrew, a masked password, a Remember me check box and a note that credentials are stored base64-obfuscated because no keyring was found" width="49%">
</p>
<p align="center"><sub><b>RD Gateway settings</b> and the <b>credentials prompt</b>, which says whether the password goes to the keyring or to a base64 file. Real dialogs in the Adwaita dark theme; the account and password shown are placeholders.</sub></p>

### Trust and consent

<p align="center">
  <img src="screenshots/certificate-trust.png" alt="Certificate prompt: the identity of the remote computer cannot be verified, with reason UnknownIssuer, a SHA-256 fingerprint and Yes, No and View certificate buttons" width="49%">
  <img src="screenshots/consent-dialog.png" alt="Unknown publisher dialog for an .rdp file, listing clipboard, printers and smart cards redirection for srv-app01.corp.example:3389" width="49%">
</p>
<p align="center"><sub><b>Certificate prompt</b> and the <b>unknown publisher</b> dialog shown for links and files that turn on redirection. The certificate prompt is the real one raised by the local shadow server's self-signed certificate; the consent dialog was opened from a staged <code>.rdp</code> file. Adwaita dark theme.</sub></p>

### Session

<p align="center">
  <img src="screenshots/session-windowed.png" alt="Windowed session titled srv-app01.corp.example - Remote Desktop Connection, Adwaita dark: two terminals (fastfetch output and a top listing) on a purple wallpaper" width="49%">
  <img src="screenshots/session-windowed-light.png" alt="The same windowed session with Adwaita light window chrome; the staged remote desktop is the same" width="49%">
</p>
<p align="center"><sub><b>Windowed session</b>, dark and light window chrome. Real captures over NLA from a local FreeRDP 3.32 shadow server; the remote desktop is the staged demo described above.</sub></p>

<p align="center">
  <img src="screenshots/session-connection-bar.png" alt="Full screen 1280x800 session with the connection bar at the top showing srv-app01.corp.example, a pin button and minimise, restore and close buttons, over the staged remote desktop" width="62%">
</p>
<p align="center"><sub><b>Connection bar</b> in a full screen session, a real capture from the local FreeRDP shadow server and the same staged demo desktop.</sub></p>

## Install

Each [GitHub release](https://github.com/AGSQ11/RDSpan/releases)
has these files (`SHA256SUMS` lists their checksums):

| File | For |
|---|---|
| `rdspan-<version>-x86_64.AppImage` | Linux x86_64, self-contained |
| `rdspan-<version>-aarch64.AppImage` | Linux arm64 (best effort, may be missing) |
| `rdspan-<version>-linux-<arch>.tar.gz` | Bare binary plus desktop file, icons, MIME type and AppStream data; unpack into a prefix |
| `rdspan-<version>-windows-x86_64.zip` | Windows 10 1809 or newer, 64-bit |

Linux AppImage:

    chmod +x rdspan-1.1.1-x86_64.AppImage
    ./rdspan-1.1.1-x86_64.AppImage /v:host

It bundles GTK 4 and its data. It needs glibc 2.35 or newer: Ubuntu 22.04, Debian 12,
Fedora 36 and later or anything newer. If FUSE 2 is missing, run it with
`--appimage-extract-and-run`. The AppImage lets GTK use X11 first and Wayland as the
fallback (`GDK_BACKEND=x11,wayland`); set `RDSPAN_GDK_BACKEND=wayland` or `=x11` to force one.

Windows: unzip the archive anywhere and run `bin\rdspan.exe` (the GTK DLLs and data sit
next to it, so keep the folder together). The Windows build keeps saved passwords in a
base64-encoded (not encrypted) file under `%APPDATA%\rdspan`, not in the Windows credential
store (see [Security](#security)). It redirects
drives (implemented through `ironrdp-rdpdr-native`, but not yet tried on a real Windows host) and
greys out the printer, smart card and port controls, because RDSpan does not implement
those on Windows yet. It does not detect the keyboard layout (US) and
does not place RemoteApp windows. Everything else uses the same engine as on Linux.
Windows builds are new and less tested than the Linux build; Linux is the focus of the project.

`pcscd` and `libopenh264` are still run-time options as described under [Run-time dependencies](#run-time-dependencies); on Windows,
H.264 looks for Cisco's `openh264-2.7.0-win64.dll` (or `openh264.dll`) in
`%APPDATA%\rdspan` or at `RDSPAN_OPENH264_PATH`.

### Run-time dependencies

| Package | Needed for |
|---|---|
| `pcscd` (`pcsc-lite`) | Smart card redirection. Socket activation is enough. Without it nothing is redirected. |
| `libopenh264` | H.264 video. Download Cisco's official 2.6.0 or 2.7.0 binary (checked by SHA-256). Set `RDSPAN_OPENH264_PATH`, or build with `h264-bundled`. |
| `cups` | Printer redirection (`lpstat`, `lp`). No cupsd, no printers. |
| A Secret Service (gnome-keyring, KWallet) | Saved passwords. Without it they go to a 0600 file, base64-encoded, NOT encrypted (see [Security](#security)). |
| PipeWire or PulseAudio (ALSA) | Sound in and microphone out |


## Command line

RDSpan accepts mstsc switches and GNU long options.

| mstsc | GNU | Meaning |
|---|---|---|
| `/v:host[:port]` | `--host` | Computer |
| `/f` | `--fullscreen` | Full screen |
| `/w:N`, `/h:N` | `--width`, `--height` | Desktop size |
| `/multimon`, `/span` | `--multimon`, `--span` | Use all monitors |
| `/admin` | `--admin` | Administrative session |
| `/public` | `--public` | Public computer |
| `/restrictedAdmin` | `--restricted-admin` | Sets the option; connecting then refuses (not supported, never ignored) |
| `/remoteGuard` | `--remote-guard` | Sets the option; connecting then refuses (not supported, never ignored) |
| `/prompt` | `--prompt` | Always ask for credentials |
| `/edit file.rdp` | `--edit` | Open the file in the dialog |
| `file.rdp` | | Connect with the file |
| `rdp://...` | `--uri` | Connect with an `rdp:` link (RDWeb) |
| `/migrate` | `--migrate` | Prints "not applicable on Linux", exit 0 |
| `/control`, `/shadow:N` | | "shadowing is not supported", exit 2 |
| `/?` | `--help` | Help |
| | `--version` | Version |

mstsc uses `/h:` for height, so help is `/?` or `--help`.

URI examples: `rdspan rdp://srv:3390` and
`rdspan "rdp://full%20address=s:srv&username=s:bob&audiomode=i:2&drivestoredirect=s:*"`.
Keys follow the [Microsoft URI scheme](https://learn.microsoft.com/en-us/windows-server/remote/remote-desktop-services/clients/remote-desktop-uri).
Only display, redirection, credential prompt and experience keys are honoured. A link
cannot set `authentication level`, an RD Gateway (`gatewayhostname`, `gatewayusagemethod`,
`gatewaycredentialssource`, `gatewayprofileusagemethod`, `promptcredentialonce`),
`alternate full address`, `enablecredsspsupport`, `negotiate security layer` or a shell;
these are logged and ignored.

Connections from a file or a link that turn on drive, clipboard, printer, smart card,
port, USB or microphone redirection show the "unknown publisher" dialog first,
like mstsc. The dialog also shows the RD Gateway, authentication level 0 and the
shell or RemoteApp program when a `.rdp` file sets them (a file with level 0 gets a
warning line), and ticks only Clipboard, Printers and Smart cards by default (drives,
USB, microphone and camera start unticked). "Don't ask again" is kept per `host:port`.

A second `rdspan file.rdp` or `rdspan rdp://...` while RDSpan is running opens a new
connection window in the running instance.

## Keyboard shortcuts

| Keys | Action |
|---|---|
| Ctrl+Alt+Break (or Pause) | Full screen on or off |
| Ctrl+Alt+End | Send Ctrl+Alt+Del |
| Alt+Page Up / Alt+Page Down | Alt+Tab / Alt+Shift+Tab on the remote computer |
| Alt+Insert | Alt+Esc |
| Alt+Home | Ctrl+Esc (Start menu) |
| Ctrl+Alt+numpad Plus | Copy the whole desktop as an image |
| Ctrl+Alt+numpad Minus | Copy the visible part of the desktop (mstsc: the active window) |

## Security

- **Links and files are untrusted.** See [Command line](#command-line) for the consent dialog. Drives, USB, microphone
  and camera start unticked.
- **Certificates.** Normal validation first; anything else goes through the authentication
  level. Level 0 accepts everything without a prompt and ignores pins. Level 1 connects
  only to pinned certificates: a host never seen before gets "Authentication level 1: the
  certificate is not pinned. Pin it now?" and only Yes plus remembering lets it through
  (the remember box is forced on); a pinned host whose certificate changed is refused.
  Levels 2 and 3 ask. A pin never tightens trust for a certificate that chains to a
  system CA.
- **NLA.** CredSSP is offered unless disabled; if the server answers with TLS only, RDSpan
  connects and shows "Network Level Authentication is not in use; the password will be sent
  inside TLS". Set `negotiate security layer:i:0` to refuse such servers.
- **Saved passwords.** On Linux, with a Secret Service they are in the system keyring.
  Without one they are in `~/.config/rdspan/credentials.json`: mode 0600, but only
  **base64-encoded, not encrypted**; anyone who can read your home directory can read them.
  The credentials prompt shows which of the two will be used. On Windows there is no
  keyring backend: passwords are always in `%APPDATA%\rdspan\credentials.json`,
  base64-encoded and **not encrypted**, with no permissions or ACL set by RDSpan (POSIX
  modes do not exist there), so they are protected only by the Windows user profile's
  existing access rules. Do not share `*` drives with servers you do not trust: that
  exposes this file too.
- **RemoteApp** windows come from the server: they are kept on the monitors, capped at
  256, and raised only while RDSpan is active, but treat their contents as untrusted.

## Data locations

| What | Where |
|---|---|
| Default connection | `~/.config/rdspan/Default.rdp` |
| Your `.rdp` files | Anywhere. The dialog opens in `~/Documents`. |
| App state (recent computers, window size, trusted hosts) | `~/.config/rdspan/state.json` |
| Trusted certificates (like ssh `known_hosts`) | `~/.local/share/rdspan/known_hosts` |
| Saved passwords | Secret Service; else `~/.config/rdspan/credentials.json` (mode 0600, passwords only base64-encoded, not encrypted). Windows: `%APPDATA%\rdspan\credentials.json`, same format, no mode or ACL set by RDSpan |
| Clipboard files received from the server | `~/.cache/rdspan/clipboard/<pid>-<n>/` (mode 0700; stale ones are purged after a day) |
| OpenH264 (user install) | `~/.local/share/rdspan/libopenh264.so` |

Paths follow `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `XDG_CACHE_HOME`.

## Environment variables

| Variable | Effect |
|---|---|
| `RDSPAN_EGFX=0` | Do not use the graphics pipeline |
| `RDSPAN_H264=0` | Force H.264 off |
| `RDSPAN_OPENH264_PATH` | Path of Cisco's `libopenh264` |
| `RDSPAN_KEYBOARD_LAYOUT` | Keyboard layout to announce to the server |
| `RDSPAN_TIMEZONE` | IANA time zone to announce instead of the system zone (for example `America/New_York`) |
| `RDSPAN_KEY_TRACE=1` | Diagnose keyboard problems: log one line per key event (key name, keycode, modifiers, local shortcut, command sent) at `info` level to stderr. **Every key you type is logged, including passwords; do not share the log if you typed secrets.** Off by default; nothing is logged about keys without it |
| `RDSPAN_ALLOW_ROOT_SHARE=1` | Allow sharing `/` as a drive |
| `RDSPAN_USB` | Extra USB redirection rules (feature `usb`) |
| `RDSPAN_PCSCD`, `RDSPAN_PCSCD_ARGS` | Test only: `pcscd` binary and arguments for the live smart card test |
| `RUST_LOG` | Log level, for example `RUST_LOG=rdspan=debug,rdspan_core=debug` |

## Build from source

You need Rust 1.94 or newer and GTK 4.6 or newer (Ubuntu 22.04 has 4.6; newer GTK dialog APIs are not used).

Ubuntu / Debian:

    sudo apt install build-essential pkg-config cmake nasm clang libgtk-4-dev \
        libasound2-dev libpcsclite-dev libsecret-1-dev libssl-dev \
        libudev-dev   # libudev-dev is only needed for the `usb` feature

Fedora:

    sudo dnf install gcc gcc-c++ pkgconf-pkg-config cmake nasm clang gtk4-devel \
        alsa-lib-devel pcsc-lite-devel libsecret-devel openssl-devel

Arch:

    sudo pacman -S base-devel cmake nasm clang gtk4 alsa-lib pcsclite libsecret openssl

Build and install (default prefix `/usr/local`):

    make
    sudo make install            # PREFIX=/usr for a distro package, DESTDIR=... for staging
    sudo make uninstall

This installs the binary, the desktop file, the icon, the MIME types for `.rdp`
files and `rdp://` links, and the AppStream metadata. Or run without installing:

    cargo run --release -p rdspan -- /v:host[:port] /f

Cargo features of crate `rdspan`:

| Feature | Default | What it does |
|---|---|---|
| `keyring` | yes | Saved passwords in the Secret Service (libsecret) |
| `h264` | yes | H.264 through EGFX; loads Cisco's OpenH264 at run time (no build dependency) |
| `smartcard` | yes | Smart card redirection through PC/SC (needs libpcsclite at build time) |
| `h264-bundled` | no | Builds OpenH264 from source (needs NASM and a C compiler) |
| `usb` | no | USB redirection (RDPEUSB) |
| `gateway-smartcard` | no | Smart card sign-in to an RD Gateway |

Example: `make FEATURES=usb,h264-bundled`.


## Testing

    cargo test --workspace

Tests against a real server are off by default. They print "skipped" unless you set the
variable:

    RDSPAN_TEST_XRDP=1 cargo test -p rdspan-core --test xrdp_loopback -- --nocapture
    RDSPAN_TEST_XRDP=1 cargo test -p rdspan-core --test xrdp_audio
    RDSPAN_TEST_XRDP=1 cargo test -p rdspan-core --test xrdp_rdpdr
    RDSPAN_TEST_XRDP_RAIL=1 cargo test -p rdspan-core --test xrdp_rail
    RDSPAN_TEST_PCSC=1 cargo test -p rdspan-core --features smartcard --test scard_live
    RDSPAN_TEST_SHADOW=1 cargo test -p rdspan-core --test shadow_loopback -- --test-threads=1 --nocapture

`shadow_loopback` needs a FreeRDP 3.32 `freerdp-shadow-cli3` on 127.0.0.1:3390 (NLA with a SAM file, user `shadowtest`) and, for the resize test, an Xvfb with `xrandr`; it covers NLA, EGFX codecs, reactivation and reconnect. CI does not run it.
They expect the test setup in `/home/user/testinfra` (outside the repository; see `crates/rdspan-core/tests/common/mod.rs`).
Lint: `make check` (fmt, clippy with `-D warnings`, tests).

## Releasing

1. Set the workspace version in `Cargo.toml` (`[workspace.package] version`), update
   `Cargo.lock` (`cargo check`), merge to `main`.
2. Tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`. The tag must equal the
   Cargo version with a `v` in front; the `Release` workflow stops at once when
   `cargo metadata` reports a different version.
3. The workflow builds the AppImage and tarball (Ubuntu 22.04, glibc 2.35 floor, checked),
   the arm64 variant (best effort) and the Windows zip, runs `--version` smoke tests,
   writes `SHA256SUMS` and creates the GitHub release with generated notes. Tags with a
   suffix (`v0.2.0-rc.1`, `-beta.1`) are marked as pre-releases.
4. File names use the tag (`rdspan-0.2.0-...`). Re-running the workflow for a tag
   replaces the assets of its release.
5. The Rust toolchain is pinned so CI results do not change when a new stable release
   adds lints. When bumping it, change `channel` in `rust-toolchain.toml` and the
   `rustup toolchain install` / `rustup default` lines of every "Install Rust toolchain"
   step in `.github/workflows/ci.yml` and `release.yml` together (no third-party toolchain
   action is used; the Windows MSYS2 job uses the
   msys2 `rust` package and is not covered by the pin).

Before the first tag, run the workflow manually with the `snapshot` input to exercise the
Windows build and the AppImage steps, which have not been run on GitHub yet.

A manual run of the workflow (Actions, Release, Run workflow) with the tag `snapshot`
rebuilds the rolling `snapshot` pre-release from the chosen branch. The packaging steps can
be tried locally with `scripts/package-linux.sh VERSION x86_64` (needs the build packages
and `GLIBC_REPORT_ONLY=1` on a newer distribution) and, in an MSYS2 UCRT64 shell,
`scripts/package-windows.sh VERSION`.

## Project layout

```
crates/
  rdspan-core/  protocol engine and settings model, no GTK:
                settings (every mstsc/.rdp option), rdpfile, engine/ (connect, session, audio,
                rdpdr drives and serial, usb, rail, gateway, h264), keymap, timezone, trust,
                credentials, app_state
    tests/      loopback and unit-level integration tests (xrdp, FreeRDP shadow, gateway mock, ...)
    tools/      gen_keymap.py and gen_windows_zones.py, which generate the keymap and time zone tables
  rdspan/       GTK4 binary: CLI, application, connection dialog, session window, RemoteApp
                windows, clipboard, consent and credentials dialogs, rdp:// link parsing
data/           .desktop file, icons, shared-mime-info for .rdp, AppStream metadata
vendor/         patched ironrdp-connector (see vendor/README.md)
scripts/        package-linux.sh and package-windows.sh (used by the release workflow),
                screenshots.sh (retakes the images in screenshots/)
docs/           USAGE, ARCHITECTURE, REVIEW and TESTPLAN
screenshots/    the images in this README
assets/         the banner at the top of this README
```

User guide: [docs/USAGE.md](docs/USAGE.md). Design record and the full parity matrix: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Release-readiness review: [docs/REVIEW.md](docs/REVIEW.md). Checklist for runs against a Windows host: [docs/TESTPLAN.md](docs/TESTPLAN.md).

## Credits

RDSpan is built on [IronRDP](https://github.com/Devolutions/IronRDP) (Devolutions) and [gtk4-rs](https://github.com/gtk-rs/gtk4-rs). Cisco's [OpenH264](https://github.com/cisco/openh264) is loaded at run time for H.264, [FreeRDP](https://github.com/FreeRDP/FreeRDP) facts were used to build the keyboard table, the Unicode CLDR `windowsZones.xml` drives time zone redirection, and xrdp and the FreeRDP shadow server are the test servers. Details and licences are in [CREDITS.md](CREDITS.md).

## License

MIT - see [LICENSE](LICENSE).

---

## Repository statistics

<p align="center">
  <a href="https://github.com/AGSQ11/RDSpan/stargazers"><img alt="GitHub stars" src="https://img.shields.io/github/stars/AGSQ11/RDSpan?style=flat-square&logo=github&label=Stars"></a>
  <a href="https://github.com/AGSQ11/RDSpan/forks"><img alt="GitHub forks" src="https://img.shields.io/github/forks/AGSQ11/RDSpan?style=flat-square&logo=github&label=Forks"></a>
  <a href="https://github.com/AGSQ11/RDSpan/issues"><img alt="Open GitHub issues" src="https://img.shields.io/github/issues/AGSQ11/RDSpan?style=flat-square&logo=github&label=Open%20issues"></a>
  <a href="https://github.com/AGSQ11/RDSpan/graphs/contributors"><img alt="GitHub contributors" src="https://img.shields.io/github/contributors/AGSQ11/RDSpan?style=flat-square&logo=github&label=Contributors"></a>
</p>

<p align="center">
  <a href="https://github.com/AGSQ11/RDSpan/releases"><img alt="Total GitHub release downloads" src="https://img.shields.io/github/downloads/AGSQ11/RDSpan/total?style=flat-square&logo=github&label=Release%20downloads"></a>
  <a href="https://github.com/AGSQ11/RDSpan/releases/latest"><img alt="Latest GitHub release" src="https://img.shields.io/github/v/release/AGSQ11/RDSpan?style=flat-square&logo=github&label=Latest%20release"></a>
  <a href="https://github.com/AGSQ11/RDSpan/commits/main"><img alt="Last commit" src="https://img.shields.io/github/last-commit/AGSQ11/RDSpan?style=flat-square&logo=github&label=Last%20commit"></a>
</p>

<p align="center"><sub>Live repository metrics. Download counts reflect GitHub release assets only, not clones or installs.</sub></p>

### Code at a glance

| Language | Lines |
|---|---|
| Rust, `crates/rdspan-core/src` | 29,343 |
| Rust, `crates/rdspan/src` | 13,728 |
| Rust, integration tests (`crates/*/tests`, `.rs` files only) | 2,433 |
| Rust, vendored `ironrdp-connector` (upstream code plus one patch) | 5,437 |
| Shell, Python, YAML, TOML | 1,604 |
| Markdown | 1,542 |
| **Total** | **54,087** |

<sub>Lines are counted with `git ls-files` and `cat | wc -l` on the tracked files of this branch after the commit that added Windows drive redirection, so blank lines and comments are included. Rust rows count `.rs` files only (test fixtures such as `.rdp` and `.h264` files are not counted). The Shell, Python, YAML and TOML row counts every tracked `.sh`, `.py`, `.yml` and `.toml` file, including the vendored crate's `Cargo.toml`. The Markdown row counts every tracked `.md` file except the vendored crate's own `CHANGELOG.md` and `README.md` (upstream documentation); screenshots and licence files are not counted. `tokei` was not available. The tree has 414 `#[test]` attributes in `crates/`; most of the live tests are off by default (see [Testing](#testing)). Reproduce with `c(){ git ls-files -z -- "$@" | xargs -0 cat | wc -l; }; c 'crates/rdspan-core/src/*.rs'; c 'crates/rdspan/src/*.rs'; c 'crates/*/tests/*.rs'; c 'vendor/ironrdp-connector/src/*.rs'; c '*.sh' '*.py' '*.yml' '*.toml'; c '*.md' ':!vendor/ironrdp-connector/*'; git grep -h '#\[test\]' -- crates | wc -l`.</sub>
