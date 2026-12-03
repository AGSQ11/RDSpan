# Security policy

RDSpan is a personal project, maintained in my spare time and offered as is (see [LICENSE](LICENSE)). I take security reports seriously, but there is no support contract, no response-time promise, and no bug bounty.

## Supported versions

Only the latest release gets security fixes. Older versions are not patched; update to the newest release instead.

## Reporting a vulnerability

**Please do not open a public issue for a security problem.**

Report it privately through GitHub security advisories: on the [AGSQ11/RDSpan](https://github.com/AGSQ11/RDSpan) repository page, open the **Security** tab and click **Report a vulnerability** (or go straight to <https://github.com/AGSQ11/RDSpan/security/advisories/new>). Include:

- the RDSpan version, how you installed it (AppImage, tarball, Windows zip or built from source) and the operating system and desktop (X11 or Wayland);
- what an attacker can do, and what they need (a hostile server, a crafted `.rdp` file or `rdp://` link, local access, user interaction);
- steps or a proof of concept that reproduce it.

I'll reply when I can and, if the report holds up, fix it in a new release. You're welcome to be credited in the release notes; say if you'd rather stay anonymous. Please give me a reasonable chance to release a fix before disclosing details publicly.

## How RDSpan handles sensitive data

The full list is in the [Security section of the README](README.md#security). In short:

- **Links and files are untrusted.** A `.rdp` file or `rdp://` link that turns on drive, clipboard, printer, smart card, port, USB or microphone redirection shows the "unknown publisher" dialog first. Drives, USB, microphone and camera start unticked. A link cannot set the authentication level, an RD Gateway, a shell and a few other keys.
- **Certificates** go through normal validation first, then through the server authentication level (0 to 3). Level 1 connects only to pinned certificates.
- **NLA.** CredSSP is offered unless disabled. If the server answers with TLS only, RDSpan connects and shows a warning banner; set `negotiate security layer:i:0` to refuse such servers.
- **Saved passwords** on Linux go to the Secret Service (system keyring) when there is one. Without one they are written to `~/.config/rdspan/credentials.json` with mode 0600, but only **base64-encoded, not encrypted**, so anyone who can read your home directory can read them. The credentials prompt shows which of the two will be used. On Windows there is no Secret Service and no Windows credential store backend: passwords always go to `%APPDATA%\rdspan\credentials.json`, base64-encoded and **not encrypted**. RDSpan sets no permissions or ACL on that file or its folder (POSIX modes do not exist there); it is protected only by the access rules the Windows user profile already gives it, so anyone who can read your profile can read the passwords.
- **Restricted admin and remote guard** are refused, because connecting with either set would delegate the password.
- **RemoteApp** windows come from the server; treat their contents as untrusted.
- **Key trace.** Setting `RDSPAN_KEY_TRACE=1` logs one line per key event to stderr, including every key you type, so passwords typed into the remote session end up in the log. It is off by default, prints a warning when on, and nothing about keys is logged without it. Do not share the log.

## Test coverage and known limits

RDSpan has been tested against xrdp and the FreeRDP 3.32 shadow server, never against a real Windows host. Kerberos and the KDC proxy, RD Gateway (mock only), smart cards with a reader, USB and serial ports against a Windows server have no live counterpart. [docs/REVIEW.md](docs/REVIEW.md) records the security review and what is still open, and [docs/TESTPLAN.md](docs/TESTPLAN.md) lists what is still to be run against a Windows host.

## Recommendations

- On Linux, install a Secret Service (gnome-keyring or KWallet) so saved passwords are kept in the keyring and not in the base64 file. On Windows there is no keyring option, so do not tick **Allow me to save credentials** for accounts you care about.
- Leave the server authentication level at 2 or 3 (or 1 for pinned hosts only) unless you have a reason; level 0 accepts every certificate without a prompt.
- Do not share `*` drives with servers you do not trust: that exposes the credentials file too.
- Treat `.rdp` files and `rdp://` links from other people as untrusted, and read the "unknown publisher" dialog before you connect.
- Download releases only from this repository's [Releases](https://github.com/AGSQ11/RDSpan/releases) page and check them against `SHA256SUMS`.

## Out of scope

- An attacker who already controls your computer or user account. They can read the credentials file and the process memory.
- Vulnerabilities in Windows, xrdp, FreeRDP or other servers and gateways themselves. Report those to the respective vendor.
- Risks you opt into: authentication level 0, a connection that falls back to TLS without NLA after you accepted the warning, or sharing drives with an untrusted server.
- Missing hardening that isn't an exploitable vulnerability, such as "should use X instead of Y" or best-practice and compliance checklists.
