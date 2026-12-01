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
- **Local devices and resources**: Printers, Clipboard. **More** opens:
  - Smart cards (needs `pcscd`)
  - Ports (serial: not supported)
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
| Ctrl+Alt+Break | Full screen on or off |
| Ctrl+Alt+End | Ctrl+Alt+Del |
| Ctrl+Alt+numpad Plus / Minus | Copy window / desktop image |

When the session ends or drops, a dialog offers **Reconnect**.

## Troubleshooting

- Wrong keys: set `RDSPAN_KEYBOARD_LAYOUT`.
- No H.264: install Cisco OpenH264 and set `RDSPAN_OPENH264_PATH`.
- Logs: `RUST_LOG=debug rdspan ...`.
