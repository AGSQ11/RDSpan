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

Tested against xrdp and the FreeRDP 3.32 shadow server (NLA, EGFX). Not tested against a real Windows host yet (see the limits below).
User guide: [docs/USAGE.md](docs/USAGE.md). Design record: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Install

Rust 1.94 or newer, GTK 4.6 or newer (Ubuntu 22.04 has 4.6; newer GTK dialog APIs are not used).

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

## Install from releases

Every tagged version has a [GitHub release](https://github.com/agsq11/RDSpan/releases)
with these files (`SHA256SUMS` lists their checksums):

| File | For |
|---|---|
| `rdspan-<version>-x86_64.AppImage` | Linux x86_64, self-contained |
| `rdspan-<version>-aarch64.AppImage` | Linux arm64 (best effort, may be missing) |
| `rdspan-<version>-linux-<arch>.tar.gz` | Bare binary plus desktop file, icons, MIME type and AppStream data; unpack into a prefix |
| `rdspan-<version>-windows-x86_64.zip` | Windows 10 1809 or newer, 64-bit |

Linux AppImage:

    chmod +x rdspan-1.1.0-x86_64.AppImage
    ./rdspan-1.1.0-x86_64.AppImage /v:host

It bundles GTK 4 and its data. It needs glibc 2.35 or newer: Ubuntu 22.04, Debian 12,
Fedora 36 and later or anything newer. If FUSE 2 is missing, run it with
`--appimage-extract-and-run`. The AppImage lets GTK use X11 first and Wayland as the
fallback (`GDK_BACKEND=x11,wayland`); set `RDSPAN_GDK_BACKEND=wayland` or `=x11` to force one.

Windows: unzip the archive anywhere and run `bin\rdspan.exe` (the GTK DLLs and data sit
next to it, so keep the folder together). The Windows build keeps saved passwords in a
base64-encoded (not encrypted) file under `%APPDATA%\rdspan`, not in the Windows credential
store (see Security). It does not
redirect drives, printers, smart cards or serial ports yet, does not detect the keyboard layout (US) and
does not place RemoteApp windows. Everything else uses the same engine as on Linux.
Windows builds are new and less tested than the Linux build.

`pcscd` and `libopenh264` are still run-time options as described below; on Windows,
H.264 looks for Cisco's `openh264-2.7.0-win64.dll` (or `openh264.dll`) in
`%APPDATA%\rdspan` or at `RDSPAN_OPENH264_PATH`.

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

## Feature parity with mstsc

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
| Keyboard: Windows key and shortcuts | Partial | mstsc key equivalents and screenshot shortcuts (see Keyboard shortcuts). Wayland needs compositor support for shortcut inhibit; verified under sway only |
| Clipboard: text, images, files | Done | Files both ways (`text/uri-list` and FileGroupDescriptorW); received files go to a private cache dir; caps: 2 GiB and 10 000 entries per paste, 30 s stall timeout. No live file paste test. |
| Drives | Done | `*`, lists, hot plug of `/media`, `/run/media`, `/mnt`. Symlinks not followed. |
| Printers | Partial | CUPS, PostScript queue only. No raw drivers. |
| Smart cards (redirection) | Partial | PC/SC. Never tried with a physical reader or a Windows server. |
| Smart card logon at connect time | Not possible | PC/SC cannot export the private key CredSSP needs |
| Serial ports ("Ports") | Done (serial only, Linux only) | `/dev/ttyS*` (real UARTs), `ttyUSB*`, `ttyACM*` as `COM1..`; override with the `.rdp` line `rdspan serialports:s:/dev/ttyUSB0=COM3;...` (mstsc has no such key). The user must be in the `dialout` group (or `uucp`). Parallel ports are not supported. ModemManager can hold USB adapters open: stop it or set udev `ID_MM_DEVICE_IGNORE=1`. Defaults (9600 8N1, mstsc timeouts) and `GET_PROPERTIES` are approximations. Not tried with a Windows server. |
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
| Alt+Page Up / Alt+Page Down | Alt+Tab / Alt+Shift+Tab on the remote computer |
| Alt+Insert | Alt+Esc |
| Alt+Home | Ctrl+Esc (Start menu) |
| Ctrl+Alt+numpad Plus | Copy the whole desktop as an image |
| Ctrl+Alt+numpad Minus | Copy the visible part of the desktop (mstsc: the active window) |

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
| `RDSPAN_TIMEZONE` | IANA time zone to announce instead of the system zone (for example `America/New_York`) |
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

## License

MIT
