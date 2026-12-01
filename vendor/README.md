# Vendored crates

## ironrdp-connector 0.12.0

Pristine crates.io 0.12.0 source plus one change, recorded in `ironrdp-connector.patch`
(`diff -ru` against the registry copy, paths `a/ironrdp-connector/...`).
`.cargo_vcs_info.json`, `Cargo.toml.orig`, `.cargo-ok` and `Cargo.lock` (unused for a path dependency) were removed; version stays 0.12.0.

The patch also adds `pub fn client_info_flags(&Config) -> ClientInfoFlags` (re-exported from the crate root) so
`engine/config.rs` unit tests can check the real wire flags for audio modes 0/1/2.

Why: `Config` cannot set `INFO_REMOTECONSOLEAUDIO` (0x2000, MS-RDPBCGR 2.2.1.11.1.1), which
mstsc sends for audio mode 1 "Play on remote computer" (with `INFO_NOAUDIOPLAYBACK` clear).
The patch adds `pub remote_console_audio: bool` to `Config`; when true the client info
flags get `REMOTE_CONSOLE_AUDIO`. Every `Config { .. }` literal must set it (RDSpan does in
`engine/config.rs`; the crate's own test literals set `false`).

Wiring: root `Cargo.toml` `[patch.crates-io] ironrdp-connector = { path = "vendor/ironrdp-connector" }`.
`--locked` builds work; `cargo tree -i ironrdp-connector` shows a single path copy.

Keep the `=0.12.0` pin exact. If it were loosened and a newer registry 0.12.x resolved, Cargo
would report "patch was not used" and the build would then fail on the missing
`remote_console_audio` field.

Building prints one harmless warning from the vendored crate (`unfulfilled_lint_expectations`
for `#[expect(single_use_lifetimes)]` in `connection.rs`); registry builds cap lints, path
builds do not. Do not edit the pristine files to silence it.

### Dropping the vendoring
Once upstream (Devolutions/IronRDP) exposes the flag in a released `ironrdp-connector`:
1. Remove the `[patch.crates-io]` section and `vendor/ironrdp-connector*`.
2. Bump `ironrdp-connector` in `[workspace.dependencies]`, adapt `engine/config.rs`
   (the `remote_console_audio` field, or upstream's name) and run `cargo update -p ironrdp-connector`.
3. Keep `tests/xrdp_audio.rs::play_on_remote_sets_remote_console_audio` as the regression test.

### Re-applying on a version bump
```
R=~/.cargo/registry/src/index.crates.io-*/ironrdp-connector-NEW
rm -rf vendor/ironrdp-connector && cp -r $R vendor/ironrdp-connector
rm -f vendor/ironrdp-connector/{.cargo_vcs_info.json,Cargo.toml.orig,.cargo-ok}
(cd vendor && patch -p1 < ironrdp-connector.patch)   # fix rejects by hand if any
```
Then regenerate the patch (`diff -ru` of a pristine copy vs `vendor/ironrdp-connector`, with
`a/`/`b/` prefixes), update the pin in `Cargo.toml`, run `cargo update -p ironrdp-connector`,
`cargo build --locked`, and the xrdp audio test.
