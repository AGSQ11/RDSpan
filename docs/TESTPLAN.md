# RDSpan test plan for Windows hosts
Run top to bottom, about two hours. Sections are in risk order.
If section 1 fails, stop and report: most later items depend on it.
Expected results follow the README parity matrix and docs/REVIEW.md sections 4 and 5 and the 1.1.0 status section.
Serial ports are item 5.4 and the time zone check is section 9.
Hosts: W = Windows 10 or 11 Pro with RDP on. S = Server 2019 or 2022 (repeat sections 1 and 2 only).
```bash
APP=./rdspan-1.1.1-x86_64.AppImage   # adjust
HOST=win11.example.lan
LOG_CONN=rdspan=debug,rdspan_core=debug,ironrdp_connector=debug
LOG_GFX=rdspan_core=debug,ironrdp_egfx=debug,ironrdp_session=debug
LOG_CH=rdspan_core=debug,ironrdp_cliprdr=debug,ironrdp_rdpdr=debug,ironrdp_rdpsnd=debug
```

## 0 Setup
```bash
sha256sum -c SHA256SUMS --ignore-missing
chmod +x rdspan-*-x86_64.AppImage
$APP --version
cat /etc/os-release | head -3; echo $XDG_SESSION_TYPE $XDG_CURRENT_DESKTOP
pkg-config --modversion gtk4     # host GTK; the AppImage bundles its own
```
Optional run-time pieces:
```bash
systemctl status pcscd | head -3        # smart cards
lpstat -e                               # CUPS queues
ls ~/.local/share/rdspan/libopenh264.so # Cisco 2.6.0 or 2.7.0, or set RDSPAN_OPENH264_PATH
```
Without libopenh264 only planar, RFX, Progressive and ClearCodec run. That is expected.
State paths (follow XDG_*):

| What | Path |
|---|---|
| Default connection | `~/.config/rdspan/Default.rdp` |
| App state, trusted `.rdp` hosts | `~/.config/rdspan/state.json` |
| Pinned certificates | `~/.local/share/rdspan/known_hosts` |
| Saved passwords | Secret Service, else `~/.config/rdspan/credentials.json` (base64 only) |
| Received clipboard files | `~/.cache/rdspan/clipboard/` |
| Screenshots | `~/Pictures/RDSpan/` |

Reset all state (also delete the RDSpan entry in Seahorse or KWallet):
```bash
rm -rf ~/.config/rdspan ~/.local/share/rdspan ~/.cache/rdspan   # everything
rm -f ~/.local/share/rdspan/known_hosts                         # pins only
```
There is no log file. RDSpan logs to stderr, so redirect it:
```bash
RUST_LOG=$LOG_CONN $APP /v:$HOST 2> rdspan.log
```
Redact before sharing. Passwords never appear. Hostnames, users and IPs do.
```bash
sed -E -e "s/$HOST/HOST/g" -e 's/[A-Za-z0-9._-]+@[A-Za-z0-9.-]+/USER@DOMAIN/g' \
    -e 's/[0-9]{1,3}(\.[0-9]{1,3}){3}/IP/g' rdspan.log > rdspan.redacted.log
```

## 1 First connection and NLA
NTLM CredSSP is verified against the FreeRDP 3.32 shadow server only (strict and loose, wrong password, trust prompt). It has never run against Windows, and Kerberos never ran live. Start from a clean state.
1.1 Password, local account, NLA on, default level.
```bash
RUST_LOG=$LOG_CONN $APP /v:$HOST 2> rdspan.log
```
- Click path: Computer, User name `.\localuser`, Connect, accept certificate, enter password.
- Expected: certificate prompt (self-signed), credentials, desktop. No "NLA is not in use" banner.
- Capture: LOG_CONN, last lines before the error.
- Diagnose: turn NLA off on the host and retry (1.6). If that works, CredSSP is the bug.
1.2 `DOMAIN\user`, then UPN `user@domain.example`. Expected: logon (UPN may fail on non-domain hosts, also in mstsc). On failure try NetBIOS then DNS domain name.
1.4 Wrong password.
- Expected: error, retry prompt, no hang, no crash.
- Capture: LOG_CONN.
1.5 NLA required (the Windows default). Confirm CredSSP ran:
```bash
grep -i 'credssp\|nla\|security protocol' rdspan.log | head
```
1.6 NLA disabled on the host (System Properties, Remote, untick the NLA box).
- Expected: connects, banner says NLA is not in use.
- Now refuse such servers:
```bash
printf 'full address:s:%s\r\nnegotiate security layer:i:0\r\n' "$HOST" > /tmp/t.rdp
$APP /tmp/t.rdp
```
- Expected: refuses to connect. Re-enable NLA on the host after.
1.7 Authentication levels. Advanced tab, or `authentication level:i:N` in a `.rdp` file.
Use a self-signed host. Delete `known_hosts` between runs.

| Level | Expected |
|---|---|
| 0 | Connects, no prompt, no pin |
| 1 | "Certificate is not pinned. Pin it now?" Yes plus remember lets it in. No refuses. |
| 2 | Certificate prompt unless pinned |
| 3 | Same as 2 |

- Capture: `RUST_LOG=rdspan_core=debug` and `cat ~/.local/share/rdspan/known_hosts`.
- Mitigate: connect once at level 2, tick remember, then raise to 1.
1.8 Pin persistence.
- Accept and remember. Quit. `cat ~/.local/share/rdspan/known_hosts` shows the host.
- Reconnect. Expected: no prompt.
- On W delete the RDP certificate in certlm.msc and restart TermService.
- Reconnect. Expected: red "certificate changed" warning. At level 1 it is refused.
1.10 Saved credentials. Tick "Allow me to save credentials". Reconnect.
- Expected: no prompt. `/prompt` always asks.
- Store: `ls -l ~/.config/rdspan/credentials.json` exists only without a Secret Service.

## 2 Graphics
2.1 EGFX with H.264 (W, libopenh264 installed).
```bash
RUST_LOG=$LOG_GFX $APP /v:$HOST 2> rdspan.log
grep -i 'avc\|h264\|openh264\|egfx\|codec' rdspan.log | head -20
```
- Expected: desktop renders. Log shows EGFX opening and AVC444 (or AVC420) frames.
- Test with a video or by dragging a window.
- Without the library: planar or RFX, picture still correct.
- Fail: black screen, frozen frames, drop right after "Configuring remote session".
- Capture: LOG_GFX, plus `ironrdp_egfx=trace` for ten seconds.
- Mitigate in order:
```bash
RDSPAN_H264=0 $APP /v:$HOST    # EGFX without H.264
RDSPAN_EGFX=0 $APP /v:$HOST    # classic bitmap path (2.2: must render, slower on video)
```
2.3 Dynamic resize. Windowed, drag the window edge.
- Expected: after a short pause the remote resolution changes. No reconnect, no black bars, no flicker loop.
- Capture: LOG_GFX. Mitigate: `dynamic resolution:i:0`.
2.4 Smart sizing (Zoom in a window). Expected: scales, aspect kept, clicks land right (test Start button and a window corner).
2.6 Colour depth. 32 bit then 16 bit:
```bash
printf 'full address:s:%s\r\nsession bpp:i:16\r\n' "$HOST" > /tmp/t16.rdp; $APP /tmp/t16.rdp
```
Expected: both connect. 16 bpp bands a little. Red stays red.
2.7 HiDPI.
```bash
GDK_SCALE=2 $APP /v:$HOST
```
On Wayland use compositor scale 150 and 200 percent.
- Expected: mouse lands on target, no black bars, sensible remote scale in Display settings.
- Capture: Linux scale, remote scale, LOG_GFX. Mitigate: fixed `desktopwidth`/`desktopheight`, smart sizing.
2.8 Multi-monitor and span (two monitors).
```bash
$APP /v:$HOST /multimon
$APP /v:$HOST /span
```
- Expected: one window per monitor, each on its own monitor, remote shows two displays.
- On Wayland the compositor places windows. Note where they land.
- Capture: `RUST_LOG=rdspan=debug,rdspan_core=debug`. Mitigate: `use multimon:i:0`.

## 3 Input
3.1 Layout. Type this row and compare with the keycaps:
```
qwertz  yxcv  ;:_-  '"@#  []{}  \|/  <>  ~^`
```
- Expected: characters match the keycaps.
- Fail: set the layout and retry:
```bash
RDSPAN_KEYBOARD_LAYOUT=0x0407 $APP /v:$HOST   # 0x0409 US, 0x040c French
```
- Capture: `RUST_LOG=rdspan=debug`, `setxkbmap -query` or `localectl status`, the remote layout (Settings, Language).
3.2 AltGr. Type `@ € { [ ] } \ | ~`. Expected: correct, no stuck Ctrl.
3.3 Dead keys. `^` then `e`, `` ` `` then `a`, `´` then `o`. Expected: `ê à ó`.
3.4 Windows key. Local Resources, Keyboard: try each of the three settings.
Test Super, Super+E, Alt+Tab, in windowed and fullscreen.
- Expected: local setting keeps Super local. Remote setting sends it to Windows. Fullscreen-only follows fullscreen.
- Wayland needs compositor shortcut inhibit (GNOME and KDE yes, some wlroots no).
- Fail: retry on X11 with `RDSPAN_GDK_BACKEND=x11`. Capture `RUST_LOG=rdspan=debug`, compositor name.
3.5 Ctrl+Alt+End. Expected: the Windows security screen.
3.6 Numpad and Pause: type `1234567890./*-+` and Enter with Num Lock on and off. In cmd run `ping -t localhost`, press Ctrl+Pause: ping stops.
3.7 Session shortcuts (also sign out from the remote once: the window must close or say why).
- Alt+Page Up, Alt+Page Down: Alt+Tab, Alt+Shift+Tab.
- Alt+Insert: Alt+Esc. Alt+Home: Start menu.
- Ctrl+Alt+numpad Plus: whole desktop image on the clipboard, file in `~/Pictures/RDSpan/`, toast.
- Ctrl+Alt+numpad Minus: visible part.
3.8 Mouse. Three buttons, wheel, horizontal wheel (Excel or a wide page), X1 and X2 (back and forward in Explorer or Edge).
- Capture: `RUST_LOG=rdspan=debug`, mouse model, `libinput debug-events` for the button.

## 4 Clipboard
Keep Notepad and Explorer open on the remote.
4.1 Text both ways. Accents, emoji, newline. Expected: identical, line endings right.
Capture: `RUST_LOG=rdspan_core=debug,ironrdp_cliprdr=debug`.
4.2 Image both ways. Linux viewer to Paint, Snipping Tool to GIMP or LibreOffice. Expected: arrives, colours right.
4.3 Files Linux to Windows: three files, then a folder with subfolders, then 100 MB:
```bash
head -c 100M /dev/urandom > /tmp/test100M.bin; sha256sum /tmp/test100M.bin
```
Expected: pastes with a progress dialog. `Get-FileHash` matches.
4.4 Files Windows to Linux: file, folder, 100 MB. Paste in the Linux file manager.
- Expected: hashes match. Files sit in `~/.cache/rdspan/clipboard/<pid>-<n>/`.
- Caps: 2 GiB, 10 000 entries, 30 s stall timeout.
- Capture: LOG_CH and `ls -lR ~/.cache/rdspan/clipboard | head`. Name the file manager.
4.5 HTML. Copy bold text and a table in Word, paste in LibreOffice Writer. Expected: formatting kept, plain text at worst. Report which.

## 5 Drives, printers, smart card, serial, USB
5.1 Drives. Local Resources, More, Drives, tick one folder, later `*` and plug a USB stick (hot plug). `/` needs `RDSPAN_ALLOW_ROOT_SHARE=1`; symlinks are not followed.
- Expected in remote Explorer: under Redirected drives and folders, `folder on HOSTNAME`, path `\\tsclient\folder`.
- Create a file there, see it on Linux. Delete from Windows, see it gone.
- Capture: LOG_CH. Slow Explorer: avoid NFS and CIFS mounts, share one folder.
5.2 Printers (needs cupsd).
```bash
lpstat -e; lpstat -d
```
- Expected: Devices and Printers on the remote lists one printer per CUPS queue, default marked.
- Print the test page (Printer properties, Print Test Page).
- Only PostScript queues. If output is garbage, note the Windows driver name.
- Capture: LOG_CH and `journalctl -u cups --since "5 min ago"`.
5.3 Smart card (reader, card, `pcscd`).
```bash
pcsc_scan                       # card visible locally first
RUST_LOG=rdspan_core=debug $APP /v:$HOST 2> rdspan.log
```
Tick Smart cards. In the session, cmd:
```
certutil -scinfo
```
- Expected: redirected reader and card listed, certificate read, PIN prompt on the remote.
- Not supported: smart card logon at connect time. Log on with a password.
- Capture: `grep -i scard rdspan.log` at `RUST_LOG=rdspan_core=trace`, plus `pcsc_scan` output.
5.4 Serial ports (Windows host, a USB serial adapter with TX wired to RX as loopback, or two adapters cross-wired).
```bash
id -nG | grep -w dialout            # else: sudo usermod -aG dialout $USER, log in again
systemctl is-active ModemManager    # if active: stop it or set ID_MM_DEVICE_IGNORE=1 in udev
# .rdp: redirectcomports:i:1   (optional: rdspan serialports:s:/dev/ttyUSB0=COM3)
RUST_LOG=rdspan_core=debug $APP /v:$HOST 2> rdspan.log
```
In the session:
```
mode COM1
powershell -c "$p=New-Object System.IO.Ports.SerialPort COM1,115200,None,8,One; $p.ReadTimeout=2000; $p.Open(); $p.Write('ping'); Start-Sleep -m 300; $p.ReadExisting(); $p.Close()"
```
- Expected: `mode COM1` lists the port, the script prints `ping` (loopback echo); unplugging the adapter while a read is pending makes the read fail instead of hanging.
- Check the name: `ttyS0` is COM1, USB adapters take the next free number, or the number from `rdspan serialports`.
- If Open fails with access denied: dialout membership, or ModemManager holding the device.
- Not supported: parallel ports. GET_PROPERTIES and the open defaults (9600 8N1, mstsc timeouts) are approximations.
- Capture: `grep -i serial rdspan.log` at `RUST_LOG=rdspan_core=trace`, and `ls -l /dev/ttyUSB*`.
5.5 USB (needs feature `usb` and write access to `/dev/bus/usb`).
```bash
lsusb      # note VID:PID
# .rdp: usbdevicestoredirect:s:USB\VID_xxxx&PID_yyyy   or RDSPAN_USB rules
```
- Expected: device in remote Device Manager. Storage, HID, hub, audio and smart card classes stay local with `*`.
- Capture: `RUST_LOG=rdspan_core=debug`, `lsusb -v`, `ls -l /dev/bus/usb/*/*`.
5.6 Drives from the Windows build of RDSpan (run on a Windows client host against a Windows server; the Windows drive code has only been compiled, never run).
```
set RUST_LOG=rdspan_core=debug
rdspan.exe /v:HOST 2> rdspan.log
```
Local Resources, More, tick `C:\` (or set `drivestoredirect:s:C:\;` in the `.rdp` file). Repeat with a folder (`C:\Users\you\Docs;`), with `*`, and with `DynamicDrives` plus a USB stick plugged in after connecting.
- Expected in remote Explorer: This PC lists Redirected drives and folders with `C on CLIENTNAME`, path `\\tsclient\C`. A folder share is `Docs on CLIENTNAME`.
- In the remote: read a file from `\\tsclient\C`; write a new file and see it on the client; list a directory; rename a file; delete a file and see it gone on the client.
- Letters are announced as `C:`: confirm the server shows `\\tsclient\C` and `C on CLIENTNAME`.
- Change notifications: in remote Explorer open `\\tsclient\C\some folder`, create or delete a file in it on the client; the listing must refresh within about a second without pressing F5. With `DEBUG` log, `Draining completed RDPDR deferred operations` appears. A program waiting on a lock must not hang.
- Not expected: `..` or a symlink or junction inside the share leading outside it. A folder entry is redirected only if it is an absolute `X:\folder` path (UNC paths such as `\\server\share`, `\\?\` and `\\.\` paths, relative paths and drive-relative paths such as `C:docs` are refused), with no `.`, `..` or empty component, no stream or wildcard syntax (`:`, `*`, `?`) or other character Windows forbids in names (`<`, `>`, `"`, `|`, control characters), and no component ending in a space or a dot; it must name an existing directory, have no reparse point (symbolic link, junction, volume mount folder, the Windows 11 `OneDrive` folder) in the path, and fit the limit of 16 folders. Anything else is skipped with a log line (`drive entry not usable` for the syntax rules, `drive folder skipped` after the file system check, `folder limit reached` beyond 16) and drive letters keep working, so `drivestoredirect:s:\\server\share\docs` is refused, not shared. Try `drivestoredirect:s:\\server\share\docs;` and confirm the log line `drive entry not usable` and that nothing is shared.
- Hot plug during connect: with `DynamicDrives`, plug a USB stick while the connection is still being made (during NLA or the logon screen); after the logon the log must show `drive arrived during the handshake; announcing` and the stick must appear on the remote. Reverse: with a USB stick plugged in before connecting, eject it during the connection; after the logon the log shows `drive removed during the handshake; removing` and the remote must not list the dead drive (a `drive catch-up failed` warning only means one drive could not be handled; the others are still processed).
- OneDrive: share `C:\Users\you\OneDrive\Docs` (Windows 11 folder redirection). The up-front check refuses a folder with a reparse point in any parent (upstream would fail every access), so it is expected to be skipped with `drive folder skipped` (or `drive folder is below a reparse point`) naming the parent, while letters keep working. If the check does not trigger (OneDrive is a plain folder on that host), the share must work. Note whether it is shared or skipped, and whether the remote can read it.
- Slow folders: share a folder on a disconnected network drive plus `C:\`; after at most 5 s the connection continues with `C:\` shared and a `folders not redirected` warning.
- Closing the session while a network drive is unreachable must not freeze the window (the drive watcher is stopped on its own thread).
- Local Resources: Printers, and in More Smart cards and Ports, are greyed out with the tooltip "Not available in the Windows build yet"; there is no banner in the session. Save a `.rdp` file and confirm `redirectprinters`, `redirectsmartcards` and `redirectcomports` keep their previous values. No printer or card must appear on the remote.
- Capture (cmd): `findstr /i /c:"redirect" /c:"drive" rdspan.log` (`redirecting drive`, `server accepted redirected drive`, `new drive; announcing`).

## 6 Audio
6.1 Play on this computer. Play a video on the remote.
- Expected: sound, no stutter over 60 s, lip sync.
- Capture: `RUST_LOG=rdspan_core=debug,ironrdp_rdpsnd=debug`, `pactl list short sinks`.
6.2 Do not play, and play on remote computer: no local sound, no remote errors.
6.3 Microphone. Tick Remote audio recording. Sound Recorder: record 10 s, play back.
- Expected: your voice. Remote Settings, Sound, Input shows Remote Audio.
- Capture: LOG, `pactl list short sources`.
6.4 Quality. `audioqualitymode:i:0`, `1`, `2` in the `.rdp` file. Expected: all connect. Note any audible difference.

## 7 Reconnect and robustness
Run with `RUST_LOG=rdspan_core=debug` and keep the log from the start.
7.1 Pull the cable (or Wi-Fi off) for 10 s.
- Expected: window freezes, auto-reconnect, session resumes with programs open.
- If you get a fresh logon screen, the ARC cookie failed (never tested).
7.2 Same for 60 s. Expected: reconnect or a dialog with Reconnect.
7.3 Sleep the laptop two minutes. Expected: reconnect or dialog, no crash, no black window.
7.4 Server reboot: `shutdown /r /t 5` on the remote.
- Expected: dialog. Reconnect fails until the host is up, then works.
7.6 Task Manager, Users, Disconnect. Expected: dialog with Reconnect. `query user` shows Disc.

## 8 RD Gateway and RemoteApp
8.1 RD Gateway (skip if none). Advanced, Connect from anywhere, or in a `.rdp` file:
```
gatewayhostname:s:gw.example.com
gatewayusagemethod:i:1
gatewaycredentialssource:i:0
```
```bash
RUST_LOG=rdspan_core=debug,ironrdp_connector=debug $APP gw.rdp 2> rdspan.log
```
- Expected: consent dialog names the gateway, gateway credentials prompt, host prompt, desktop.
- Fail: HTTP 401 or 403, tunnel authorize failure.
- Capture: log, and the gateway event log (TerminalServices-Gateway).
- Mitigate: `gatewayusagemethod:i:0` to bypass. Check gateway certificate and credentials source.
- A gateway with a consent notice will not work.
8.2 RemoteApp from RDWeb. Download the `.rdp`:
```bash
RUST_LOG=rdspan_core=debug $APP ~/Downloads/app.rdp 2> rdspan.log
```
- Expected: unknown publisher dialog, no desktop window, program opens as a local window.
- Closing the last window ends the session.
8.3 Hand-written RemoteApp. On W set `fDisabledAllowList=1` (DWORD) under
`HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Terminal Server\TSAppAllowList`.
```
full address:s:HOST
remoteapplicationmode:i:1
remoteapplicationprogram:s:||notepad
remoteapplicationname:s:Notepad
```
- Expected: Notepad window with title and icon, typing and clipboard work.
- Fail: blank or no window, session exits at once, wrong position.
- Capture: `rdspan_core=debug,ironrdp_session=debug`.
- Mitigate: X11 (`RDSPAN_GDK_BACKEND=x11`), or `remoteapplicationmode:i:0`.
- RAIL has never completed a live handshake. Any success is a first.

## 9 Time zone
9.1 Match.
```bash
timedatectl | grep 'Time zone'
```
In the session: Settings, Time and language, Date and time.
- Expected: zone name and clock match Linux, DST right.
- The host must not disable time zone redirection by policy.
9.2 Override.
```bash
RDSPAN_TIMEZONE=America/New_York $APP /v:$HOST
```
- Expected: remote shows Eastern. Also try `Asia/Kolkata` and `UTC`.
- Capture: `RUST_LOG=rdspan_core=debug`, `grep -i timezone rdspan.log`.

## 10 Wayland versus X11
```bash
echo $XDG_SESSION_TYPE
$APP /v:$HOST                              # AppImage default: X11 first, Wayland fallback
RDSPAN_GDK_BACKEND=wayland $APP /v:$HOST   # AppImage only
RDSPAN_GDK_BACKEND=x11 $APP /v:$HOST
GDK_BACKEND=wayland rdspan /v:$HOST        # non-AppImage builds
```
10.1 Shortcut inhibit. Fullscreen, Keyboard set to remote, press Super and Alt+Tab. Expected: remote only. Compare per backend.
10.2 Fractional scaling 125 and 150 percent. Expected: mouse correct, resize works.
Capture: `RUST_LOG=rdspan=debug`, compositor and version.

## 11 Public mode and consent dialog
11.1 Public mode:
```bash
$APP /v:$HOST /public
```
Expected: no save-credentials option, no new entry in `~/.config/rdspan/state.json`,
`Default.rdp` unchanged (compare `stat`), no "don't ask again" boxes.
11.2 Consent dialog. `/tmp/c.rdp`:
```
full address:s:HOST
drivestoredirect:s:*
redirectclipboard:i:1
redirectprinters:i:1
```
```bash
$APP /tmp/c.rdp
```
- Expected: unknown publisher dialog, drives unticked.
- Untick printers, Connect. Remote shows no tsclient drive and no printers.
- Rerun with "Don't ask me again". Expected: no dialog, `trusted_rdp_hosts` in `state.json`.
- `$APP /edit /tmp/c.rdp` shows the normal dialog.

## 12 Reporting template
One per failing item.
```text
Item:            (for example 2.1 EGFX AVC444)
Result:          FAIL / PARTIAL / OK
RDSpan:          (--version, AppImage name, sha256)
Linux:           (distro, version, kernel)
Session:         (X11 or Wayland, compositor and version)
GTK:             (pkg-config --modversion gtk4, or from the log)
Windows host:    (Win 11 23H2 Pro, Server 2022, build, domain or not)
Network:         (LAN, VPN, gateway)
Env vars set:    (RDSPAN_*, GDK_*, RUST_LOG)
.rdp keys:       (non-default only, no passwords)
What I did:      (exact click path or command)
Expected:
Got:
Mitigation tried and result:
Log excerpt (redacted, 30 lines around the first ERROR or WARN):

  <paste>
```
Find the first error:
```bash
grep -n -i -m1 'error\|warn' rdspan.redacted.log
sed -n "$((N-15)),$((N+15))p" rdspan.redacted.log    # N = line number from above
```