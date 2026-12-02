# Using RDSpan

RDSpan looks and works like mstsc. This page walks through the dialog tab by tab.
Choose **Show Options** to see the tabs. **Hide Options** collapses them.

## General

- **Computer**: host name or address, `host:port`, or `[ipv6]:port`. The list holds the
  last 10 computers.
- **User name**: `user`, `DOMAIN\user` or `user@domain`.
- **Allow me to save credentials**: after you connect, the password goes to the
  Secret Service, or without one a 0600 file with base64-encoded (not encrypted) passwords.
  The credentials prompt shows which.
- **Save**, **Save As**, **Open**: standard `.rdp` files. The default file is
  `~/.config/rdspan/Default.rdp`.

If no password is saved, or the file says "prompt for credentials", you get the
credentials prompt.

## Display

- **Size slider**: from 640x480 to full screen. Full screen is the default.
- **Use all my monitors for the remote session**: multi-monitor.
- **Colors**: colour depth.
- **Display the connection bar when I use full screen**: the bar at the top.
  Pin it to keep it visible.
- In a window, "Zoom" scales the remote desktop to the window (smart sizing).
  Resizing the window changes the remote resolution (dynamic resolution).

## Local Resources

- **Remote audio**: play on this computer, do not play, or play on the remote
  computer (limited, see README).
- **Remote audio recording**: use the microphone.
- **Keyboard**: where to send Windows key and Alt+Tab. On Wayland this needs the
  compositor to allow shortcut inhibition.
- **Time zone**: the remote session uses this computer's time zone (set `RDSPAN_TIMEZONE`
  to announce another one). The server must allow time zone redirection.
- **Local devices and resources**: Printers, Clipboard. **More** opens:
  - Smart cards (needs `pcscd`)
  - Ports (serial only): local `/dev/ttyS*` (real UARTs), `ttyUSB*` and `ttyACM*` appear on the remote as `COM1`.. (`ttyS0` is `COM1`). Your user needs access to the device nodes: the `dialout` group (`uucp` on Arch/Fedora), then log in again. ModemManager probes USB serial adapters and can hold them open: stop it or add a udev rule `ENV{ID_MM_DEVICE_IGNORE}="1"` for the adapter. To choose ports yourself add `rdspan serialports:s:/dev/ttyUSB0=COM3;/dev/ttyS1=COM1` to the `.rdp` file (an RDSpan key; mstsc has none). Parallel ports are not supported.
  - Drives: pick folders or mounts to share. Symlinks inside a share are not followed.
  - Video capture devices (not supported)
  - USB devices (build with feature `usb`)

## Experience

- **Connection speed**: presets (modem to LAN, or detect automatically). They set the
  wallpaper, font smoothing, composition, drag, animation and theme options.
- **Persistent bitmap caching** (saved, not used yet), **Reconnect if the connection is dropped**.

## Advanced

- **Server authentication**: if the certificate is not trusted, choose
  connect and don't warn, warn me, or do not connect. Warn shows the certificate
  prompt. Accepted certificates are pinned in `~/.local/share/rdspan/known_hosts`.
  A changed certificate is flagged.
- **Connect from anywhere**: RD Gateway settings (server, logon method,
  use for local addresses).

## Connecting from a file or a link

`rdspan file.rdp` and `rdspan rdp://...` connect without showing the dialog.
Because the source may not be yours, RDSpan shows the mstsc "unknown publisher" dialog
when the connection redirects drives, clipboard, printers, smart cards, ports, USB
devices or the microphone, or names an RD Gateway, authentication level 0 or a shell
or RemoteApp program. Drives, USB, microphone and camera start unticked.

1. Read the remote computer name.
2. Untick the resources you do not want to share. This applies to this connection only.
3. Tick **Don't ask me again for connections to this computer** to skip the dialog
   for that `host:port`. It is kept in `~/.config/rdspan/state.json`
   (`trusted_rdp_hosts`). Remove it there to ask again.
4. Choose **Connect** or **Cancel**.

Opening a file with `/edit file.rdp` shows the normal dialog instead.

## In a session

| Keys | Action |
|---|---|
| Ctrl+Alt+Break (or Pause) | Full screen on or off |
| Ctrl+Alt+End | Ctrl+Alt+Del |
| Alt+Page Up / Alt+Page Down | Alt+Tab / Alt+Shift+Tab on the remote computer |
| Alt+Insert | Alt+Esc (cycle programs in the order they were started) |
| Alt+Home | Ctrl+Esc (Start menu) |
| Ctrl+Alt+numpad Plus | Copy the whole remote desktop as an image |
| Ctrl+Alt+numpad Minus | Copy the visible part of the desktop as an image (mstsc copies the active window; RDSpan does not know remote window rectangles outside RemoteApp) |

These follow Microsoft's Remote Desktop keyboard shortcut list and work whatever the
keyboard setting is. Screenshots also go to `~/Pictures/RDSpan/<host>-<time>.png` and
show "Screenshot copied" for two seconds.

The window is titled `<host> - Remote Desktop Connection`. A windowed session reopens at
its last size (`winposstr`; the position too on X11, not on Wayland), and a session
started from the dialog updates `winposstr` in `Default.rdp`.

**Public mode** (`/public`, `public mode:i:1`): no saved credentials, no recent
computers list, no "don't ask again" for certificates or file consent, and no
`Default.rdp` updates. A certificate pin the connection cannot proceed without is still
kept.

When the session ends or drops, a dialog offers **Reconnect**.

## Troubleshooting

- Wrong keys: set `RDSPAN_KEYBOARD_LAYOUT`.
- No H.264: install Cisco OpenH264 and set `RDSPAN_OPENH264_PATH`.
- Black screen or corrupt picture: try `RDSPAN_EGFX=0` (classic bitmap path), then `RDSPAN_H264=0`.
- Wrong time on the remote: check `timedatectl`, or set `RDSPAN_TIMEZONE`.
- Logs: `RUST_LOG=debug rdspan ...`.
- A key does not reach the remote (for example Ctrl+C): run `RDSPAN_KEY_TRACE=1 rdspan ... 2>trace.log` and read the key lines; the log contains everything you type, passwords included, so do not share it if you typed secrets.
