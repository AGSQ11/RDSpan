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

## Status

| Area | Status |
|---|---|
| Workspace, settings model, engine contract | Done (scaffold) |
| Connection dialog | Planned |
| RDP engine | Planned |
| `.rdp` files | Planned |
| Clipboard, drives, audio, printers | Planned |

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the design record and parity matrix.

## License

MIT
