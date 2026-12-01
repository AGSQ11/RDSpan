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

## Run-time dependencies

| Package | Needed for |
|---|---|
| `pcscd` (`pcsc-lite`) | Smart card redirection. Socket activation is enough. Without it nothing is redirected. |
| `libopenh264` | H.264 video. Download Cisco's official 2.6.0 or 2.7.0 binary (checked by SHA-256). Set `RDSPAN_OPENH264_PATH`, or build with `h264-bundled`. |
| `cups` | Printer redirection (`lpstat`, `lp`). No cupsd, no printers. |
| A Secret Service (gnome-keyring, KWallet) | Saved passwords. Without it they go to a 0600 file, base64-encoded, NOT encrypted (see Security). |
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

## Feature parity with mstsc

Done = works and is tested at least against xrdp or in unit tests.
Partial = works with the stated limit. Not possible = no Linux path today.

| mstsc option | Status | Notes |
|---|---|---|
| General: computer, user, domain, save and open `.rdp` | Done | MRU list, saved credentials |
| Remember me, prompt for credentials | Done | libsecret, else a base64 file (not encrypted); the prompt says which |
| NLA (CredSSP), TLS, certificate prompt | Partial | TLS and the certificate prompt verified; CredSSP is untested against a live server (xrdp has no NLA). Authentication levels 0 to 3. If the server falls back to TLS only, a warning banner appears. |
| Server authentication level | Done | Level 1 connects only to pinned certificates: an unknown one gets a "Pin it now?" prompt (Yes plus remember is the only way on); a changed one is refused |
| Display: size, full screen, colour depth, connection bar | Done | Ctrl+Alt+Break toggles full screen |
| Dynamic resolution, smart sizing | Done | |
| Multiple monitors, span, selected monitors | Partial | One window per monitor; Wayland cannot place windows itself |
| Audio playback on this computer | Partial | PCM, ADPCM, G.711, Opus. No AAC. |
| Audio "play on remote computer" | Partial | Sent as "do not play"; the connector lacks the console audio flag |
| Microphone | Done | |
| Keyboard: Windows key and shortcuts | Partial | Wayland needs compositor support for shortcut inhibit |
| Clipboard: text, images, files | Done | Files both ways (`text/uri-list` and FileGroupDescriptorW); received files go to a private cache dir; caps: 2 GiB and 10 000 entries per paste, 30 s stall timeout. No live file paste test. |
| Drives | Done | `*`, lists, hot plug of `/media`, `/run/media`, `/mnt`. Symlinks not followed. |
| Printers | Partial | CUPS, PostScript queue only. No raw drivers. |
| Smart cards (redirection) | Partial | PC/SC. Never tried with a physical reader or a Windows server. |
| Smart card logon at connect time | Not possible | PC/SC cannot export the private key CredSSP needs |
| Serial ports | Not possible | No Linux port backend in IronRDP |
| Cameras (video capture) | Not possible | Windows only backend; no V4L2 backend yet |
| USB devices | Partial | Feature `usb`. Not tried with a Windows server. Needs `/dev/bus/usb` access. |
| WebAuthn, location | Not possible | Not implemented |
| Experience: connection type, wallpaper, themes, fonts, compression | Done | |
| Persistent bitmap caching, network and bandwidth autodetect | Not wired | Parsed and saved in the `.rdp` file; the engine ignores them |
| H.264 / AVC444 | Partial | Needs OpenH264; only EGFX hosts (Windows 10+, Server 2016+). xrdp never uses it. Verified only with the bundled decoder in a unit test; never against a live server. |
| RemoteFX, planar, ClearCodec | Done | |
| Auto-reconnect | Done | |
| Gateway (RD Gateway, KDC proxy) | Partial | Tested only against an in-process mock. No live gateway. No consent notice screen. |
| RemoteApp (RAIL) | Partial | Wired into the app: `remoteapplicationmode:i:1` opens no desktop window, each remote program window becomes a local window (`rail/`, `session/remoteapp.rs`); the session ends when the last window closes. Unit and demo tested; no live server handshake observed (the xrdp test does not pass). Window placement is clamped to the monitors (32 px stay visible), at most 256 windows, z-order applied only while an RDSpan window is active. |
| Entra ID sign-in | Not possible | Not implemented |
| Load balance info, redirection | Done | |
| Administrative session | Done | |
| Public mode (`/public`) | Partial | Parsed and saved only; it does not change credential or cache behaviour |
| Restricted admin, remote guard | Partial | Settings kept in the `.rdp` file; the connector ignores them (warning) |
| Shadowing (`/shadow`, `/control`) | Not possible | Prints a message, exit 2 |

Wayland notes: window placement, capturing the Windows key and some key combinations
depend on the compositor. Use `RDSPAN_KEYBOARD_LAYOUT` if the keyboard layout is wrong.

## Security

- **Links and files are untrusted.** See the consent dialog above. Drives, USB, microphone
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
- **Saved passwords.** With a Secret Service they are in the system keyring. Without one
  they are in `~/.config/rdspan/credentials.json`: mode 0600, but only **base64-encoded,
  not encrypted**; anyone who can read your home directory can read them. The credentials
  prompt shows which of the two will be used. Do not share `*` drives with servers you
  do not trust: that exposes this file too.
- **RemoteApp** windows come from the server: they are kept on the monitors, capped at
  256, and raised only while RDSpan is active, but treat their contents as untrusted.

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
| Saved passwords | Secret Service; else `~/.config/rdspan/credentials.json` (mode 0600, passwords only base64-encoded, not encrypted) |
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
| `RDSPAN_ALLOW_ROOT_SHARE=1` | Allow sharing `/` as a drive |
| `RDSPAN_USB` | Extra USB redirection rules (feature `usb`) |
| `RDSPAN_PCSCD`, `RDSPAN_PCSCD_ARGS` | Test only: `pcscd` binary and arguments for the live smart card test |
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

They expect the xrdp test setup in `/home/user/testinfra` (outside the repository; see `crates/rdspan-core/tests/common/mod.rs`).
Lint: `make check` (fmt, clippy with `-D warnings`, tests).

## License

MIT
