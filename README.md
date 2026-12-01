# RDSpan

RDSpan is a native Linux (GTK4) clone of Windows Remote Desktop Connection
(`mstsc.exe`), written in Rust on top of [IronRDP](https://github.com/Devolutions/IronRDP).
Goal: mstsc feature parity, `.rdp` file compatibility, no web view.

## Build dependencies

Rust 1.94 or newer (stable), GTK 4.12+ development files, ALSA, PC/SC, libsecret,
cmake, nasm, a C compiler and clang.

Ubuntu / Debian:

    sudo apt install build-essential pkg-config cmake nasm clang libgtk-4-dev \
        libasound2-dev libpcsclite-dev libsecret-1-dev libssl-dev

Fedora:

    sudo dnf install gcc gcc-c++ pkgconf-pkg-config cmake nasm clang gtk4-devel \
        alsa-lib-devel pcsc-lite-devel libsecret-devel openssl-devel

Arch:

    sudo pacman -S base-devel cmake nasm clang gtk4 alsa-lib pcsclite libsecret openssl

## Build and run

    cargo build --release
    cargo run -p rdspan -- /v:host[:port] /f
    cargo run -p rdspan -- --help

Optional cargo features (crate `rdspan`): `keyring` (default), `h264`, `h264-bundled`,
`gateway-smartcard`, `usb`, `smartcard`.

The `smartcard` feature (smart card redirection) links libpcsclite at build time
(`libpcsclite-dev` / `pcsc-lite-devel` / `pcsclite`) and needs the `pcscd` daemon running at
runtime (`pcscd` / `pcsc-lite` package, `pcscd.socket` activation is enough); without the
daemon nothing is redirected. Live checks: `RDSPAN_TEST_PCSC=1 cargo test -p rdspan-core
--features smartcard --test scard_live -- --nocapture`.

## Status

| Area | Status |
|---|---|
| Workspace, settings model, engine contract | Done |
| Connection dialog (five mstsc tabs), `.rdp` open/save | Done |
| Application wiring: dialog, engine, session window, hide/re-present dialog, reconnect | Done (connect.rs) |
| Credentials: saved-password lookup/store, credentials prompt | Done (verified against xrdp up to the prompt) |
| Certificate trust prompt and trust store | Done (prompt verified against xrdp; engine owns lookup/remember) |
| RDP engine over TLS (xrdp: RemoteFX, fast-path) | Done (engine tests against xrdp) |
| Session window, keyboard and mouse input, connection bar, full screen | Built; end-to-end screenshots against xrdp are only partially captured, see the integration notes |
| Clipboard, drives, audio, printers | Done in the engine/GTK layers; clipboard bridge attached per session |

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the design record and parity matrix.

## License

MIT
