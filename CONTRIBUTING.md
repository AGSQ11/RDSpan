# Contributing to RDSpan

Thank you for improving RDSpan. RDSpan is a Rust workspace with two crates: `rdspan-core` (the protocol engine, settings model and `.rdp` handling, no GTK) and `rdspan` (the GTK4 application). Linux is the focus; the Windows build exists but is newer and less tested.

## Development setup

Install:

- Rust 1.94 or newer (CI pins the toolchain in `rust-toolchain.toml`, with `rustfmt` and `clippy`);
- GTK 4.6 or newer and the build packages from [Build from source](README.md#build-from-source) (`pkg-config`, `cmake`, `nasm`, `clang`, GTK 4, ALSA, PC/SC, libsecret and OpenSSL development files).

From the repository root:

```sh
cargo run --release -p rdspan -- /v:host[:port]
```

The engine is in `crates/rdspan-core/src/engine/`; the dialog, session window and RemoteApp windows are in `crates/rdspan/src/`. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) is the design record, and [docs/USAGE.md](docs/USAGE.md) walks through the dialog. Do not use real hosts or real credentials for experiments.

## Checks

`make check` runs the same gates as CI:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
```

Clippy runs with `-D warnings`, so new warnings fail the build. If you bump the Rust toolchain, change `channel` in `rust-toolchain.toml` and the toolchain lines of the workflows in `.github/workflows/` together (see [Releasing](README.md#releasing)).

## Tests against a real server

Tests that need a running server are off by default; they print "skipped" unless you set their variable. They are not run by CI. The commands are in [Testing](README.md#testing):

- `RDSPAN_TEST_XRDP=1` (and `RDSPAN_TEST_XRDP_RAIL=1`) for the xrdp loopback, audio, drive and RemoteApp tests;
- `RDSPAN_TEST_SHADOW=1` for the FreeRDP 3.32 shadow server (NLA, EGFX, reactivation, reconnect), with `--test-threads=1`;
- `RDSPAN_TEST_PCSC=1` for the live smart card test.

They expect the test setup described in `crates/rdspan-core/tests/common/mod.rs`, which lives outside the repository. If you change behaviour that one of these covers, say in the pull request whether you ran it. [docs/TESTPLAN.md](docs/TESTPLAN.md) is the checklist for runs against a Windows host.

## Documentation

The status of every mstsc option is in the [parity table](README.md#parity-with-mstsc) and in the matrix in `docs/ARCHITECTURE.md`. A row says **Done** only when it was tested at least against xrdp, the FreeRDP shadow server or in unit tests, and names the caveat otherwise. Keep both tables in step with the code, and do not upgrade a status without a test that shows it.

## Pull requests and commits

- Keep a pull request to one topic, and add a line to `CHANGELOG.md` under the next version for anything a user would notice.
- Commit messages are short and in the imperative, naming the area first when that helps (`rdpdr: build serial ports before the emptiness check`). Explain the why in the body when it is not obvious.
- Leave vendored code alone: `vendor/ironrdp-connector` is the registry source plus the patch recorded in `vendor/ironrdp-connector.patch` (see `vendor/README.md`).

## Security issues

Do not open a public issue for a vulnerability. See [SECURITY.md](SECURITY.md).

## License

There is no contributor license agreement. By contributing you agree that your contribution is released under the project's [MIT license](LICENSE).
