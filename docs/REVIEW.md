# RDSpan release-readiness review

## Status after fixes

Applied on top of 17e04ff (uncommitted). Of the six items in "What I would fix before telling anyone to use it on production":
1. DONE. URI allow-list no longer has `authentication level`, gateway keys, `promptcredentialonce`, `alternate full address` (unit test); the consent dialog shows gateway host, level 0, shell/RemoteApp program, level-0 warning for `.rdp` files, defaults Drives/USB/microphone/camera to unticked, and keys "don't ask again" by `host:port`. `enablecredsspsupport`/`negotiate security layer` were never in the URI list (now tested).
2. DONE. TLS-only fallback emits a Status plus a new `EngineEvent::Warning` banner. Level 1 with an unpinned host asks "Pin it now?"; only accept plus remember connects (also for the gateway certificate). The CredSSP downgrade check itself has no unit test (it needs a live connector state); not observed against a real server.
3. DONE. The credentials prompt names the backend (keyring or base64 file); `default_store()` caches its probe; README says "base64, not encrypted".
4. DONE. Makefile `BIN` follows the real target dir (`cargo metadata` with jq, else `CARGO_TARGET_DIR`, else `target`); README/ARCHITECTURE rows corrected (clipboard files, public mode, bitmap cache/autodetect, NLA, H.264, RAIL, test helper path, libudev-dev, files table, env vars).
5. PARTLY. RAIL placement is clamped to the monitors (32x32 px stay visible), windows are capped at 256, and the z-order is applied only while an RDSpan window is active. Not done: remote windows are still undecorated when the server draws its own frame; placement is X11 only; monitor geometry is used because GTK 4 has no work-area API.
6. DONE. The app now handles `open`/`command-line`, so a second `rdspan file.rdp` or `rdp://` opens a window in the running instance (checked under Xvfb).

Still open from the text below: T1, T2 (level 0 stays "accept everything"), T4, S3 on `*` drives (default is now unticked, content is not read-only), printers still default on, CredSSP, EGFX, RAIL, gateway, smart card and USB never exercised live, `tests/xrdp_rail.rs` still fails. The review text below describes the tree before these fixes.

## Status 1.1.0 (2026-12-01)

Verified live since the fixes above, against a FreeRDP 3.32.2 shadow server (`crates/rdspan-core/tests/shadow_loopback.rs`, `RDSPAN_TEST_SHADOW=1`, 127.0.0.1:3390, SAM file) and a headless sway:
- NLA/CredSSP (NTLM), strict and loose validation, connects and paints.
- Wrong password: `AuthenticationFailed`, no hang; the certificate trust prompt appears before CredSSP starts (self-signed server, level 2).
- EGFX with RemoteFX, RemoteFX Progressive and Planar, and the classic bitmap fallback, each checked by comparing composed pixels with the server screen; keyboard input reaches the server.
- Server-driven resize (deactivation-reactivation with EGFX ResetGraphics) and the reactivation fix: channel data that arrives during the second Demand Active is no longer lost.
- Reconnect after a cut TCP connection (a normal NLA logon, because no server sends a cookie).
- Wayland under sway (headless): shortcut inhibit, fullscreen toggle, clipboard against xrdp (`testinfra/wayland.md`).

Still no live counterpart: Kerberos and the KDC proxy, RD Gateway (mock only), RAIL (`tests/xrdp_rail.rs` still fails), smart card with a reader, H.264 decode over EGFX (the shadow build has no H.264), Display Control resize against a server that offers it, the auto-reconnect cookie, audio content (channel liveness only), real multi-monitor hardware, GNOME-specific Wayland behaviour, serial ports against a Windows server, and any Windows host at all.

Items 1 to 6 above and the open list still stand except NLA and EGFX: the "CredSSP, EGFX ... never exercised live" statements below are superseded for NTLM CredSSP and for RemoteFX, Progressive and Planar.

Commit 17e04ff, branch claude/epic-bell-tjy2al, tree clean. Reviewer: independent, read-only (this file is the only thing written).
Verdict: usable for a supervised first trial against a Windows host with the mitigations in section 5. Not ready to be the default handler for `.rdp`/`rdp://` links from untrusted sources (section 2, items S1 to S3). CredSSP, EGFX, RAIL, gateway, smart card and USB have never run against a real counterpart.

## 1. Documentation truthfulness

Env vars, paths and CLI switches checked by grep. All documented env vars exist with the same spelling: `RDSPAN_EGFX` (only the exact value `0` disables; engine/channels.rs:84), `RDSPAN_H264` (`0`/`false`/`off`), `RDSPAN_OPENH264_PATH`, `RDSPAN_KEYBOARD_LAYOUT`, `RDSPAN_ALLOW_ROOT_SHARE` (exact `1`, and the entry must equal the canonical path), `RDSPAN_USB`. Paths match (`dirs::config_dir/data_dir/cache_dir`, `Default.rdp`, `state.json`, `known_hosts`, `credentials.json`). Every CLI switch in the table is in `translate_mstsc_args`, and `--help`/`--version` print. Undocumented: `--dump-args`, `RDSPAN_PCSCD*`, `RDSPAN_RAIL_USER/PASSWORD`, `RDSPAN_TEST_PASSWORD` (test and debug only), the openh264 search path `$XDG_DATA_HOME/rdspan/libopenh264.so` (documented only in module docs), and the clipboard cache dir `$XDG_CACHE_HOME/rdspan/clipboard/` (not in the README Files table).

Overclaims (docs say more than code or tests support):
- README/ARCH "Administrative session, public mode: Done". `public_mode` is parsed, stored and written to `.rdp`, but nothing reads it (grep: only settings.rs/rdpfile.rs/app.rs). `/public` does not stop saved credentials or bitmap caching. Administrative session is wired (connect.rs:481). Mark public mode "Stored only".
- README "Experience: connection type, wallpaper, ..., compression: Done". Wallpaper/theme/font flags and compression (RDP6.1) are wired in config.rs. `bitmap_cache_persist_enable`, `bitmap_cache_size`, `network_auto_detect`, `bandwidth_auto_detect` have no consumer in `engine/`. The "Persistent bitmap caching" checkbox does nothing.
- ARCH "RemoteApp ... tested against xrdp, tests/xrdp_rail.rs". I ran it; it FAILS (section 4). It has never observed a `WindowCreated` from a real server. README says "Partial", which is fair; ARCH wording is not.
- README "NLA (CredSSP), TLS, certificate prompt: Done". ARCH admits CredSSP was "not tried against a Windows host". The test server (xrdp 0.9.24 here) does not support NLA at all (testinfra/README), so CredSSP/NTLM/Kerberos have zero live evidence and no unit test of the handshake (it is all IronRDP). The README row should read "TLS Done; CredSSP untested".
- README "Dynamic resolution, smart sizing: Done" and "Display ... Done": covered by one xrdp resize test (`connect_input_resize_disconnect`) plus unit tests; no GUI test. Acceptable but thin.
- README "Auto-reconnect: Done": `auto_reconnect_events` passes against xrdp; the ARC cookie path (session.rs:811) only exists on Windows hosts and is untested.
- README "RemoteFX, planar, ClearCodec: Done". xrdp offers RemoteFX; ClearCodec/Planar/Progressive arrive only through EGFX, which xrdp never opens. Unit-level only.
- README "Microphone: Done", "Audio playback: Partial": one xrdp test (`playback_and_capture_stay_connected`) proves the channels stay up; no audible or captured data was verified. Done is generous.
- README "Load balance info, redirection: Done": MAX_REDIRECTS=3 logic is unit tested only; no live redirect.
- ARCH "H.264 ... Done": the `h264_decode` test silently SKIPs when no decoder is present (it printed `SKIP:` and passed in 0.00s here). Nothing exercised H.264 on this run.

Underclaims / contradictions:
- README clipboard row says "Files are not copied". The code implements file copy both ways (engine/clipboard/files.rs, clipboard.rs docs: FileGroupDescriptorW, 2 GiB cap, 0700 cache dir). Either the README is stale or the feature is gated off; the UI hookup exists (`text/uri-list` in `clipboard/mod.rs`). ARCH says "files later". Pick one; the file path is a security-relevant feature (S6).
- README says tests expect "`tests/common/mod.rs`"; real path is `crates/rdspan-core/tests/common/mod.rs`, and `/home/user/testinfra` is not in the repo.
- README "Rust 1.94 or newer": Cargo has `rust-version = "1.94"`, rust-toolchain.toml says `stable`; built here with 1.97. Fine.
- README apt line omits `libudev-dev`, which CI installs (needed for `usb`/all-features). Not needed for default features.
- `/restrictedAdmin` row in the CLI table says "Sets the option"; correct, and the engine only warns (connect.rs:468).

## 2. Security review

### Certificate trust (engine/connect.rs, gateway.rs `make_trust_callback`, trust.rs)
Flow: rustls strict validation against system roots first. Only on failure does the callback run. `trust_outcome`: level 0 accepts always without looking at known_hosts; level 1 accepts only a stored fingerprint match, else rejects (so an unseen self-signed Windows cert is refused with no way to pin it from the UI); levels 2 and 3 behave identically (match accepts, else ask). Mismatch gives a red "WARNING: the certificate changed ..." line with both fingerprints. Dialog defaults to No, shows SHA-256, has "View certificate". "Remember" writes `host[:port] sha256:<hex>` (lower-case host, port omitted for 3389, IPv6 bracketed), file 0600 in a 0700 dir, write via tmp+rename. A stored pin plus a changed cert plus "Remember" silently replaces the pin after one click. Decisions are memoised per fingerprint within a connection. Findings:
- T1: A certificate that chains to a system CA is accepted even if known_hosts holds a different pin for that host. Pins never tighten CA trust. Acceptable, but the doc says "like ssh known_hosts"; it is not.
- T2: Level 0 ignores a stored pin and a mismatch. Combined with S1 this is the weakest link.
- T3: Level 1 with a self-signed Windows host cannot connect and there is no "pin this fingerprint" UI. The owner must connect once at level 2, accept, then switch to 1. Documented only in a code comment.
- T4: No locking around read-modify-write of known_hosts; two windows remembering at once can drop a line (low).
- T5: Level 3 equals level 2; mstsc treats 3 as "no requirement", so behaviour matches no mstsc mode exactly.

### NLA policy
Defaults: `enable_credssp_support=true`, `negotiate_security_layer=true`, so the client offers HYBRID and falls back to TLS; strict only when negotiate is false (config.rs:48). No warning is shown when the server downgrades to TLS-only. In the TLS-only path the client sends saved credentials in the Info PDU (autologon, config.rs:381). A MITM holding an accepted/level-0 cert can strip NLA and receive the password. mstsc behaves the same, but it does show a banner. Risk S4.

### Credential storage
Secret Service via libsecret when a lookup probe succeeds, else `~/.config/rdspan/credentials.json` (0600, dir 0700, tmp+rename, `create_new`). The fallback is base64. Labelling: module docs say "obfuscation, not encryption" and the only runtime notice is a `tracing::debug!`, so it is invisible by default. The README Files table, ARCH and USAGE ("or a private file") never say base64 or "readable by anyone who can read your home". `StoreKind` exists but is not used by any UI code (grep of `crates/rdspan/src`: zero hits). The fallback is silent and chosen per call (`default_store()` probes D-Bus on every get/set). Verdict: NOT clearly labelled. Also note S5 (drive `*` exposes this file).
`Credentials` Debug redacts the password. No `tracing` call logs a password, PIN or cookie (grep of all macros). `connect.rs:42` logs `credentials = ?creds` at debug, which prints `<redacted>`. I did not audit what ironrdp crates log at `RUST_LOG=trace`; do not post trace logs without checking.

### Hostile `.rdp` / `rdp://`
Consent dialog (consent_dialog.rs) fires for file or URI autoconnect when any of these is on: drives, clipboard, printers, smart cards, ports, USB, audio capture, video capture. Hosts ticked "don't ask again" are keyed by host only (case-insensitive, any port) in state.json. All boxes default ticked. Clipboard defaults on, so almost every file triggers the dialog; a file with `redirectclipboard:i:0` and nothing else connects with no dialog.
NOT gated, and set-able from a hostile file: `authentication level` (file and URI), `enablecredsspsupport`/`negotiate security layer` (file), `gatewayhostname`/`gatewayusagemethod`/`gatewaycredentialssource` (file and URI), `alternate full address`/`full address` target, `alternate shell`, `remoteapplicationprogram`, `shell working directory` (file only), `redirectwebauthn` (default true, not shown), `redirectlocation`, `keyboardhook`, `autoreconnection`. The dialog shows only "Remote computer: <host>"; it does not show the gateway, the auth level or the shell.
`alternate shell` is correctly not honoured from URIs (uri.rs ALLOWED list, unit tested, incl. `%0A` smuggling). `authentication level` IS in the URI allow-list, contrary to README's "only display, redirection, credential prompt, gateway and experience keys".
Drives: explicit entries `/`, `/etc`, `/proc`, `/sys`, `/dev`, `/boot` are refused unless `RDSPAN_ALLOW_ROOT_SHARE=1` and the entry is spelled canonically (exact equality, rdpdr.rs:431). `/root`, `/home`, `/etc/ssh`, `/var`, `~/.ssh` and `~` are allowed. `*` = $HOME plus every real non-network mount except `/`, read-write, no read-only option anywhere.

Concrete attack chains (by reading; not executed):
- S1 (High): `rdp://full%20address=s:real-host&authentication%20level=i:0&gatewayhostname=s:evil.example&gatewayusagemethod=i:1`. Level 0 means no TLS warning for the gateway (same callback), and `use_remote_creds = prompt_credential_once` defaults to true (gateway.rs:320), so the credentials typed for the real host go to the attacker's gateway. The consent dialog (shown only because clipboard defaults on) says nothing about the gateway.
- S2 (High): same link without gateway, `authentication level=i:0` against a MITM-able network: no cert prompt at all, pinned mismatch ignored.
- S3 (Medium): `.rdp` with `drivestoredirect:s:*` and a plausible host; user clicks Connect on an all-ticked dialog and the remote server gets read/write on `$HOME`, including `~/.config/rdspan/credentials.json` (base64 passwords), `~/.ssh`, and `~/.local/share/rdspan/known_hosts`. Mitigation exists (untick); default is the unsafe choice, unlike mstsc where drives are off by default.

### Hostile server
- S4 above (NLA downgrade, no banner).
- S5: `*` drives expose credentials.json to any server the user shares with (see S3).
- S6 clipboard files: server-supplied names are split on `\`/`/`, each component sanitised (`.`, `..`, empty, `/`, NUL refused), written into `$XDG_CACHE_HOME/rdspan/clipboard/<pid>-<n>/` with `create_new`, mode 0600, dir 0700, 2 GiB and 10 000 entry caps, 30 s stall timeout; unit tests cover `..\x`. Looks sound. Local-to-remote serving requires canonical path under a copied root, symlinks excluded. A remote file named `a\b` becomes a nested path, which is fine. Not verified live (no live file paste test).
- Drive IRPs: confinement is ironrdp-rdpdr-native (`openat2 RESOLVE_NO_SYMLINKS|NO_XDEV`, `..` refused, fd table bounded). RDSpan tests `..`, symlink and root-swap escapes (rdpdr.rs tests ~1700 to 1830); the xrdp drive test proves read/write works. Writable by default.
- RAIL (HIGH for spoofing, no data risk): window x/y/size from the server are applied with `place()` -> `x11::move_resize` with only a 1..32767 clamp (rail/x11.rs:209). No clamp to the monitor work area, no cap on window count, server controls raise (`x11::raise`) and undecorated (`!local_frame`) windows. A hostile RemoteApp server can place chrome-less windows over local windows (fake login prompts) or off-screen. X11 only; on Wayland placement is a no-op.
- Pointer bitmaps: width/height are u16 but must fit the supplied buffer (`rgba.len() >= w*h*4`), hotspot clamped; memory bounded by what the decoder produced. Frame rects clamped to the image (session.rs:154); region list capped at 24; in-flight 64 MiB budget. RAIL icons capped 256 px.
- Printers: jobs are streamed by ironrdp-rdpdr-native to `lp -d <queue>`; RDSpan adds no size cap or per-job confirmation (not verified in the native crate). A server can print unlimited pages to a redirected CUPS queue. Printers default ON and appear in the consent dialog.
- USB (feature off by default): rules only from `.rdp` `usbdevicestoredirect` and `RDSPAN_USB`; consent covers it. No physical test.
- Server redirection PDU: client re-uses the typed credentials against the redirected host (3 hops); with level 0 the second host gets no warning. mstsc does the same.

### Temp files and permissions
state.json, known_hosts, credentials.json, Default.rdp written via `.tmp.<pid>` + rename; trust and credentials with 0600 `create_new`. A stale tmp from a crash is removed before reuse. Clipboard cache 0700, stale dirs older than a day are purged. No `/tmp` use in production code. `ensure_private_dir` forces 0700 only on a directory named `rdspan` or newly created ones (and the test helper chmods `/tmp` to 0700, which breaks xrdp; documented in testinfra).

### Other
- Single instance (functional/security-adjacent): `gtk::Application::builder().application_id(APP_ID).build()` with no flags and no `HANDLES_COMMAND_LINE`. By GApplication semantics a second `rdspan rdp://...` or `rdspan file.rdp` while a window is open only activates the first instance and the new arguments are dropped. Not run (no display); worth a 30-second manual check, since the desktop file registers `x-scheme-handler/rdp`.
- Strict TLS everywhere, rustls with ring; no `danger_accept_invalid_certs` found. The `ReqwestNetworkClient` is used for Kerberos KDC traffic.

## 3. Build and run on a clean machine
- Package lists: apt/dnf/pacman cover gtk4, alsa, pcsclite, libsecret, openssl, cmake, nasm, clang. Matches what the binary links (`ldd`: libgtk-4, libasound, libsecret-1, libpcsclite; zero missing). `libudev-dev` missing from README (only needed with `--features usb`). nasm/clang/cmake are needed even without `h264-bundled`; probably for the audio/opus or ring toolchain, so the list is safe but over-broad. Not tested on a clean container.
- `cargo build --release -p rdspan`: finished, 20.2 MB binary at `/home/user/cargo-target/release/rdspan`.
- `make -n install PREFIX=<scratch>/prefix`: paths are sane (`bin/rdspan`, `share/applications`, `share/mime/packages`, `share/metainfo`, `share/icons/hicolor/{scalable,48x48,128x128,256x256}/apps`, `share/licenses/rdspan/LICENSE`); update-* helpers skipped when DESTDIR set. BUG: `BIN := target/release/rdspan` is hard-coded. This machine's `~/.cargo/config.toml` sets `target-dir = /home/user/cargo-target`, so `make install` would stop at `install: cannot stat target/release/rdspan` after a successful build. The dry run hides this. Any user with `CARGO_TARGET_DIR` or a global target-dir hits it.
- Desktop file: `Exec=rdspan %U`, `Icon=io.github.agsq11.rdspan` (installed as svg + 3 pngs with that name), `MimeType=application/x-rdp;x-scheme-handler/rdp;` matches the shared-mime XML (`application/x-rdp`, `*.rdp`/`*.RDP`) and metainfo `<provides>`; `StartupWMClass` equals `APP_ID`. `desktop-file-validate` clean. `appstreamcli` is present but I did not run it. Release date in metainfo is 2026-12-01.
- `rdspan --version` -> `rdspan 0.1.0`. `--help` and `/?` print clap help (no mention of mstsc `/v:` syntax except in each description; no `rdp://` positional example). `/migrate` exits 0 with message; `/control` exits 2 "shadowing is not supported".
- Uninstall leaves icons/MIME caches stale (does not rerun gtk-update-icon-cache); minor.

## 4. Test honesty
`cargo test --workspace`: all green. Result lines:
- rdspan unit (main.rs): `74 passed`; clipboard_probe `4 passed`; rail_probe `8 passed`; session_demo bin `60 passed` (re-compiles the same session modules, so it is double counting).
- rdspan-core lib: `192 passed`. Integration: gateway_mock 1, h264_decode 2, rdpfile_compat 12, scard_live 1, xrdp_audio 1, xrdp_loopback 3, xrdp_rail 1, xrdp_rdpdr 1. Doc-tests 0.
- Unique tests: about 192 + 22 + 86 = 300 (core 214, rdspan 86). The xrdp/scard/h264 ones "pass" in 0.00s when ungated; do not count them as evidence.

Env-gated runs (start-xrdp.sh, helper holds the lock, no flock wrapper):
- `RDSPAN_TEST_XRDP=1 ... --test xrdp_loopback`: `test result: ok. 3 passed` (auto_reconnect_events, connect_16bpp, connect_input_resize_disconnect), 5.80 s.
- `RDSPAN_TEST_XRDP=1 ... --test xrdp_rdpdr`: `test result: ok. 1 passed` (drive_visible_and_writable_from_server), 15.46 s.
- `RDSPAN_TEST_XRDP=1 ... --test xrdp_audio`: `test result: ok. 1 passed` (playback_and_capture_stay_connected), 12.91 s.
- `RDSPAN_TEST_XRDP=1 RDSPAN_TEST_XRDP_RAIL=1 ... --test xrdp_rail`: `test result: FAILED. 0 passed; 1 failed`. Message: `no WindowCreated within 20 s; saw [Status.., Connected { width: 1024, height: 768 ...}, Clipboard(Ready)]`. The test's own header says it fails by design with a window manager in the xrdp session. Reproduced twice. So RAIL has zero positive live evidence.
- `RDSPAN_TEST_PCSC=1 ... --features smartcard --test scard_live`: `ok. 1 passed` (pcscd, zero readers).

Features with NO automated or live verification (try these first on a real Windows host, in this order of value/risk):
1. CredSSP/NLA with NTLM, and Kerberos/KDC proxy (xrdp has no NLA; nothing live ever ran this).
2. EGFX graphics pipeline, ClearCodec/Progressive/Planar, H.264 AVC420/AVC444 (no Windows host; h264_decode skips without libopenh264).
3. Real-certificate paths: CA-chained cert, name mismatch, Windows self-signed cert prompt, pin persistence across restarts (unit tests only).
4. RD Gateway (HTTP/WebSocket + RPC-over-HTTP): tested only against an in-process mock; the production TLS/HTTP-auth path `connect_gateway` is explicitly uncovered (gateway_mock.rs header). No consent notice screen.
5. RemoteApp/RAIL (see failing test), including window placement, icons, taskbar.
6. Smart card redirection with a reader, and against a Windows server; smart card logon is unsupported.
7. USB redirection (feature off), cameras/serial/WebAuthn/location (unsupported).
8. Multi-monitor on real hardware and span; Wayland behaviour (shortcut inhibit, placement) and HiDPI. Only Xvfb/xrdp-driven runs exist.
9. Auto-reconnect with ARC cookie, server redirection/load-balancing, session reconnect after sleep.
10. Printer jobs through CUPS to a Windows spooler; clipboard file transfer; audio quality (only channel liveness tested); Ctrl+Alt+Del / keyboard layout detection on non-US layouts.

## 5. Top 10 risks for Windows 10/11 and Server 2019/2022 (ranked)
1. CredSSP/NLA failure never exercised. Symptom: "Authentication error"/CredSSP error after the certificate prompt, or immediate disconnect; Server 2022 or hardened hosts reject NTLM or require specific CredSSP versions. Mitigate: confirm user format `DOMAIN\user`; set `negotiate security layer:i:1` and `enablecredsspsupport:i:1` (default); for a diagnostic only, temporarily turn NLA off on the host. Use `RUST_LOG=rdspan_core=debug`.
2. EGFX/H.264 black or corrupted screen, frozen frames, or an immediate drop after "Configuring remote session" (this is the first real EGFX peer). Mitigate: `RDSPAN_EGFX=0` (classic bitmap path), then `RDSPAN_H264=0` to keep EGFX without AVC. Without libopenh264 only lossless codecs are used.
3. Windows self-signed certificate: with default level 2 you get the prompt; at level 1 (`authentication level:i:1`) every self-signed host is refused with no pin UI (T3). Symptom: "authentication level 1: the certificate is not trusted". Mitigate: connect once at level 2 and tick "Don't ask again", then raise to 1; check `~/.local/share/rdspan/known_hosts`. A reissued Windows cert shows the red "certificate changed" warning.
4. RD Gateway mismatch (untested live). Symptom: HTTP 401/403, tunnel authorize failure, or "cannot connect through gateway"; consent-notice-gated gateways will not work. Mitigate: set `gatewayusagemethod:i:0` to bypass; verify gateway cert and credentials source (reuse of host password is the default).
5. Credentials reuse and prompts: saved password under file fallback is base64 only; if no Secret Service the prompt "Remember me" writes plaintext-equivalent. Symptom: no keyring prompt, `credentials.json` appears. Mitigate: run gnome-keyring/KWallet, or do not tick save. Also 2FA/Entra/AAD hosts: sign-in impossible (`enablerdsaadauth` unsupported).
6. Keyboard: Windows key / Alt+Tab not captured on Wayland, wrong layout on the server. Symptom: shortcuts go to the local desktop, wrong characters. Mitigate: `RDSPAN_KEYBOARD_LAYOUT=0x0409` (or KLID), keyboard setting "always" with a compositor that supports shortcut inhibit, X11 session.
7. RAIL against Windows (unverified, would be the first real handshake). Symptom: blank/no window, session exits when last window closes, windows mispositioned on Wayland. Mitigate: use a full desktop session (`remoteapplicationmode:i:0`); on RAIL use X11; treat window content as untrusted (see S-RAIL).
8. Resolution/multimon: dynamic resize spurious reconnects, black bars with HiDPI scaling, multimon/span fails on Wayland (no placement). Mitigate: fixed `desktopwidth/height`, `use multimon:i:0`, `dynamic resolution:i:0` (supported setting), smart sizing.
9. Drive and printer redirection side effects: `*` shares $HOME read-write with the Windows host and "Printers" is on by default; hot-plug watcher polls `/proc/self/mounts`. Symptom: sluggish Explorer on `tsclient`, unexpected local exposure. Mitigate: list an explicit folder in `drivestoredirect`, untick drives and printers in the consent dialog, avoid NFS/CIFS mounts.
10. Link handling and single instance: second `rdspan rdp://` while a window is open may do nothing (to verify), and the Makefile install path bug may leave you with no installed binary or desktop entry. Mitigate: run from the build tree (`cargo run --release -p rdspan -- /v:host`), `make install` with `CARGO_TARGET_DIR` unset or patch `BIN`. Also `/restrictedAdmin` and `/remoteGuard` are accepted but ignored; a host that requires Restricted Admin will fail with a logon error.

## 6. Code-quality summary
- Size: 34 190 lines Rust total (rdspan-core 22 470, rdspan 11 720). No file over 2000 lines. Top 10: engine/rdpdr.rs 1920, engine/gateway.rs 1295, engine/scard.rs 1273, engine/session.rs 1145, rdpfile.rs 1139, engine/scard/real.rs 1090, engine/clipboard.rs 1064, rdspan/rail/window.rs 1019, engine/rail/processor.rs 1016, rdspan/session/mod.rs 1007. rdpdr.rs is close to the limit and mixes mounts, CUPS, hotplug and dispatch.
- Dependencies: `cargo tree -e normal --prefix none -p rdspan | sort -u | wc -l` = 517 (458 for rdspan-core). Cargo.lock 5 120 lines. Many exact-pinned (`=`) 0.1/0.2 IronRDP crates (`ironrdp-mstsgu 0.1.0`, `rdpeusb`, `rdpadrv`, `rdpemsc`), so security fixes need manual bumps.
- `unsafe`: 26 sites. 21 lines in rdspan/src/rail/x11.rs (dlsym on `RTLD_DEFAULT` for GDK/Xlib symbols, `transmute` to fn pointers, XID calls); 3 libc calls in engine/rdpdr.rs (getrlimit, setrlimit, poll); 1 `localtime_r` in engine/config.rs; 1 lifetime extension of a PC/SC `Card` for a transaction guard in engine/scard/real.rs:591 (argued safe by field drop order; the one to read twice). Tests: 1 `flock`. All have SAFETY comments except the x11 set (not reviewed one by one).
- `.expect()` in non-test code, three sites: rdspan/src/rail/fb.rs:71 (1x1 cairo surface), rdspan-core/src/engine/audio.rs:120 (`"set above"` invariant), rdspan/src/bin/session_demo.rs:381 (demo binary). All low risk.
- Duplicated logic: the "write tmp file + rename (+0600)" pattern is hand-copied in trust.rs, credentials.rs, app_state.rs and rdpfile.rs; the host/port normaliser exists in `settings::split_host_port`, `trust::normalize_key`, `credentials::credential_key` and `connect::trust_key` (four forms of the same key; a mismatch between them would silently break pins or saved passwords); `bin/session_demo.rs` recompiles the GTK session modules (60 duplicated tests, longer builds); `default_store()` probes D-Bus on every call.
- Lint/CI: CI runs fmt, clippy `-D warnings --all-features`, build, tests, doc, desktop/appstream validation. No cargo-audit/deny, no integration job against xrdp, no clean-container install check.

### What I would fix before telling anyone to use it on production
1. Remove `authentication level` and gateway keys from the URI allow-list, or put them (and gateway host, auth level != 2, alternate shell, remote app program) into the consent dialog. Default consent boxes for drives to unticked.
2. Add a visible banner or prompt when NLA is requested but TLS-only is selected; add a "pin this certificate" path for level 1.
3. Label the file credential fallback in the UI and README ("base64, not encrypted") and show it at save time.
4. Fix `Makefile` BIN for non-default target dirs; fix README clipboard-files and `public mode`/persistent bitmap rows; correct ARCH RAIL "tested".
5. Clamp RAIL windows to the monitor work area and cap window count; always decorate or mark remote windows.
6. Verify GApplication single-instance behaviour for link activation.
