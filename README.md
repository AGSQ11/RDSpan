# RDSpan

RDSpan is a native Linux (GTK4) clone of Windows Remote Desktop Connection
(`mstsc.exe`). It is written in Rust on top of [IronRDP](https://github.com/Devolutions/IronRDP).
It has the same tabs and options, reads and writes the same `.rdp` files, and uses
no web view. It works on X11 and Wayland.

![Connection dialog](docs/screenshots/dialog-general.png)

| | | |
|---|---|---|
| ![Local Resources tab](docs/screenshots/dialog-local-resources.png) | ![Credentials prompt](docs/screenshots/credentials.png) | ![Certificate prompt](docs/screenshots/certificate-trust.png) |
| ![Windowed session](docs/screenshots/session-windowed.png) | ![Unknown publisher dialog](docs/screenshots/consent-dialog.png) | |

Tested against xrdp. Not tested against a real Windows host yet (see the limits below).
User guide: [docs/USAGE.md](docs/USAGE.md). Design record: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Install

Rust 1.94 or newer, GTK 4.12 or newer.

Ubuntu / Debian:

    sudo apt install build-essential pkg-config cmake nasm clang libgtk-4-dev \
        libasound2-dev libpcsclite-dev libsecret-1-dev libssl-dev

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

## Run-time dependencies

| Package | Needed for |
|---|---|
| `pcscd` (`pcsc-lite`) | Smart card redirection. Socket activation is enough. Without it nothing is redirected. |
| `libopenh264` | H.264 video. Download Cisco's official 2.6.0 or 2.7.0 binary (checked by SHA-256). Set `RDSPAN_OPENH264_PATH`, or build with `h264-bundled`. |
| `cups` | Printer redirection (`lpstat`, `lp`). No cupsd, no printers. |
| A Secret Service (gnome-keyring, KWallet) | Saved passwords. Without it they go to a 0600 file. |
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
| `/restrictedAdmin` | `--restricted-admin` | Sets the option; the engine only warns |
| `/remoteGuard` | `--remote-guard` | Sets the option |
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
Only display, redirection, credential prompt, gateway and experience keys are honoured.

Connections from a file or a link that turn on drive, clipboard, printer, smart card,
port, USB or microphone redirection show the "unknown publisher" dialog first,
like mstsc.

## Feature parity with mstsc

Done = works and is tested at least against xrdp or in unit tests.
Partial = works with the stated limit. Not possible = no Linux path today.

| mstsc option | Status | Notes |
|---|---|---|
| General: computer, user, domain, save and open `.rdp` | Done | MRU list, saved credentials |
| Remember me, prompt for credentials | Done | libsecret, file fallback |
| NLA (CredSSP), TLS, certificate prompt | Done | Server authentication levels 0 to 3 |
| Server authentication level | Done | Level 1 refuses untrusted certificates without asking |
| Display: size, full screen, colour depth, connection bar | Done | Ctrl+Alt+Break toggles full screen |
| Dynamic resolution, smart sizing | Done | |
| Multiple monitors, span, selected monitors | Partial | One window per monitor; Wayland cannot place windows itself |
| Audio playback on this computer | Partial | PCM, ADPCM, G.711, Opus. No AAC. |
| Audio "play on remote computer" | Partial | Sent as "do not play"; the connector lacks the console audio flag |
| Microphone | Done | |
| Keyboard: Windows key and shortcuts | Partial | Wayland needs compositor support for shortcut inhibit |
| Clipboard: text, images | Done | Files are not copied |
| Drives | Done | `*`, lists, hot plug of `/media`, `/run/media`, `/mnt`. Symlinks not followed. |
| Printers | Partial | CUPS, PostScript queue only. No raw drivers. |
| Smart cards (redirection) | Partial | PC/SC. Never tried with a physical reader or a Windows server. |
| Smart card logon at connect time | Not possible | PC/SC cannot export the private key CredSSP needs |
| Serial ports | Not possible | No Linux port backend in IronRDP |
| Cameras (video capture) | Not possible | Windows only backend; no V4L2 backend yet |
| USB devices | Partial | Feature `usb`. Not tried with a Windows server. Needs `/dev/bus/usb` access. |
| WebAuthn, location | Not possible | Not implemented |
| Experience: connection type, wallpaper, themes, fonts, compression | Done | |
| H.264 / AVC444 | Partial | Needs OpenH264; only EGFX hosts (Windows 10+, Server 2016+). xrdp never uses it. |
| RemoteFX, planar, ClearCodec | Done | |
| Auto-reconnect | Done | |
| Gateway (RD Gateway, KDC proxy) | Partial | Tested only against an in-process mock. No live gateway. No consent notice screen. |
| RemoteApp (RAIL) | Partial | Wired into the app: `remoteapplicationmode:i:1` opens no desktop window, each remote program window becomes a local window (`rail/`, `session/remoteapp.rs`); the session ends when the last window closes. Tested only against xrdp (connects, attaches, waits for the program; xrdp sends no RAIL handshake while a WM runs). Not tried live on Windows. |
| Entra ID sign-in | Not possible | Not implemented |
| Load balance info, redirection | Done | |
| Administrative session, public mode | Done | |
| Restricted admin, remote guard | Partial | Settings kept in the `.rdp` file; the connector ignores them (warning) |
| Shadowing (`/shadow`, `/control`) | Not possible | Prints a message, exit 2 |

Wayland notes: window placement, capturing the Windows key and some key combinations
depend on the compositor. Use `RDSPAN_KEYBOARD_LAYOUT` if the keyboard layout is wrong.

## Keyboard shortcuts

| Keys | Action |
|---|---|
| Ctrl+Alt+Break (or Pause) | Full screen on or off |
| Ctrl+Alt+End | Send Ctrl+Alt+Del |
| Ctrl+Alt+numpad Plus | Copy the active window as an image |
| Ctrl+Alt+numpad Minus | Copy the whole desktop as an image |

## Files

| What | Where |
|---|---|
| Default connection | `~/.config/rdspan/Default.rdp` |
| Your `.rdp` files | Anywhere. The dialog opens in `~/Documents`. |
| App state (recent computers, window size, trusted hosts) | `~/.config/rdspan/state.json` |
| Trusted certificates (like ssh `known_hosts`) | `~/.local/share/rdspan/known_hosts` |
| Saved passwords | Secret Service; else `~/.config/rdspan/credentials.json` (mode 0600) |

Paths follow `XDG_CONFIG_HOME` and `XDG_DATA_HOME`.

## Environment variables

| Variable | Effect |
|---|---|
| `RDSPAN_EGFX=0` | Do not use the graphics pipeline |
| `RDSPAN_H264=0` | Force H.264 off |
| `RDSPAN_OPENH264_PATH` | Path of Cisco's `libopenh264` |
| `RDSPAN_KEYBOARD_LAYOUT` | Keyboard layout to announce to the server |
| `RDSPAN_ALLOW_ROOT_SHARE=1` | Allow sharing `/` as a drive |
| `RDSPAN_USB` | Extra USB redirection rules (feature `usb`) |
| `RUST_LOG` | Log level, for example `RUST_LOG=rdspan=debug,rdspan_core=debug` |

## Testing

    cargo test --workspace

Tests against a real server are off by default. They print "skipped" unless you set the
variable:

    RDSPAN_TEST_XRDP=1 cargo test -p rdspan-core --test xrdp_loopback -- --nocapture
    RDSPAN_TEST_XRDP=1 cargo test -p rdspan-core --test xrdp_audio
    RDSPAN_TEST_XRDP=1 cargo test -p rdspan-core --test xrdp_rdpdr
    RDSPAN_TEST_XRDP_RAIL=1 cargo test -p rdspan-core --test xrdp_rail
    RDSPAN_TEST_PCSC=1 cargo test -p rdspan-core --features smartcard --test scard_live

They expect the xrdp test setup in `/home/user/testinfra` (see `tests/common/mod.rs`).
Lint: `make check` (fmt, clippy with `-D warnings`, tests).

## License

MIT
