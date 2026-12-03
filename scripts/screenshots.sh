#!/usr/bin/env bash
# Retakes every screenshot in screenshots/ from the real application.
#
# What it does
#   * Xvfb (default :97, 1920x1200x24) with openbox (no decoration for RDSpan windows, so a
#     capture is exactly the GTK window; dialogs are centred like on a desktop) and a
#     second Xvfb (:98, 1280x800) for the full screen shot.
#   * A private HOME/XDG_* tree (nothing of yours leaks in): Inter 10 as GTK font,
#     slight hinting, no sub-pixel colour, a pre-seeded recent-computers list, and a
#     gtk.css that only hides the keyboard focus ring on buttons and combos.
#   * A "remote desktop": its own Xvfb (:96, 1280x800) with openbox (Breeze-ob), a
#     gradient wallpaper and two xterms, shared by `freerdp-shadow-cli3` on port 3389
#     (NLA, SAM file). The client runs in a private mount namespace
#     (`unshare -m`) where a bind-mounted /etc/hosts maps srv-app01.corp.example to
#     127.0.0.1 and, for the dialog shots, tmpfs mounts over /media and /mnt hold two demo
#     drives (bind mounts of fixture directories under $WORK). Both live only in that
#     namespace and vanish with it, so nothing on the host is changed and the window
#     title reads like a host. Needs root (mount).
#     The dialog also lists any other real storage mount of the machine you run it on
#     (ext4, xfs, ...), so the drive list of a retake depends on the host.
#   * Captures are `import -window <id>` of the toplevel (no black band, no border),
#     then size-optimised losslessly (convert -strip, optipng if installed; never quantised).
#
# Needs: Xvfb xdotool xwininfo imagemagick (import, convert, display) openbox xterm unshare
#        ss freerdp-shadow-cli3 the Inter and JetBrains Mono fonts and a
#        built client (cargo build --release -p rdspan).
# Credentials: SHADOW_USER (default shadowtest), SHADOW_PASSWORD (default ShadowTest123!)
#        and the FreeRDP SAM file SHADOW_SAM (default ~/.cache/rdspan-shots/sam), which must
#        hold that account. Create it once with the FreeRDP tools (the program is called
#        winpr-hash3 in the Debian/Ubuntu package winpr3-utils, winpr-hash elsewhere):
#          mkdir -p ~/.cache/rdspan-shots
#          winpr-hash3 -u shadowtest -p 'ShadowTest123!' -f sam > ~/.cache/rdspan-shots/sam
#        (one line, user:domain:LMhash:NThash:::). The script stops with this hint when the
#        file or freerdp-shadow-cli3 is missing.
# Display numbers: DISPLAY_BASE (default 96) is the remote desktop, +1 the client, +2 the
#        full screen client. The script only stops processes it started itself and only
#        removes the lock of a display whose lock-file PID is no longer running; if a
#        display is in use it stops and asks you to set another DISPLAY_BASE.
# Usage: scripts/screenshots.sh [outdir]      (default: <repo>/screenshots)
#        ONLY=sessions scripts/screenshots.sh  retakes only the session shots
set -u
REPO=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$REPO/screenshots}
BIN=${RDSPAN_BIN:-${CARGO_TARGET_DIR:-$REPO/target}/release/rdspan}
SHADOW_USER=${SHADOW_USER:-shadowtest}
SHADOW_PASSWORD=${SHADOW_PASSWORD:-ShadowTest123!}
SHADOW_SAM=${SHADOW_SAM:-${XDG_CACHE_HOME:-$HOME/.cache}/rdspan-shots/sam}
[ -x "$BIN" ] || { echo "build first: cargo build --release -p rdspan ($BIN)"; exit 1; }
missing=()
for t in Xvfb xdotool xwininfo import convert display openbox xterm unshare ss freerdp-shadow-cli3; do
  command -v "$t" >/dev/null || missing+=("$t")
done
[ ${#missing[@]} -eq 0 ] || { echo "missing tools: ${missing[*]}"; exit 1; }
[ -s "$SHADOW_SAM" ] || {
  echo "SAM file not found: $SHADOW_SAM"
  echo "create it with the FreeRDP tools (winpr-hash3 is winpr-hash on some distributions):"
  echo "  mkdir -p \"$(dirname "$SHADOW_SAM")\""
  echo "  winpr-hash3 -u '$SHADOW_USER' -p '<password>' -f sam > \"$SHADOW_SAM\""
  echo "or point SHADOW_SAM at an existing one (SHADOW_USER and SHADOW_PASSWORD must match it)"
  exit 1
}
WORK=$(mktemp -d /tmp/rdspan-shots.XXXXXX)
mkdir -p "$OUT"
BASE=${DISPLAY_BASE:-96}
case $BASE in ''|*[!0-9]*) echo "DISPLAY_BASE must be a number"; exit 1;; esac
REMOTE=:$BASE MAIN=:$((BASE + 1)) FULL=:$((BASE + 2))
SIZE_MAIN=1920x1200 SIZE_FULL=1280x800
PIDS=() CLIENT_PID='' SHADOW_PID=''
cleanup() {
  local rc=$?
  if [ $rc -ne 0 ]; then # keep the evidence visible: the logs go with $WORK
    for l in shadow client; do
      [ -s "$WORK/$l.log" ] && { echo "--- last lines of the $l log ($WORK/$l.log) ---"; tail -n 20 "$WORK/$l.log"; }
    done
  fi
  # only processes this script started: the client, the shadow server, Xvfb and openbox
  kill $CLIENT_PID $SHADOW_PID "${PIDS[@]}" 2>/dev/null
  wait $CLIENT_PID "${PIDS[@]}" 2>/dev/null
  rm -rf "$WORK"
  return $rc
}
trap cleanup EXIT

# ---- private environment --------------------------------------------------------------
ENVD=$WORK/env
seed_env() { # fresh config dir per launch
  rm -rf "$ENVD"; mkdir -p "$ENVD/config/gtk-4.0" "$ENVD/config/rdspan" "$ENVD/data" "$ENVD/home" "$ENVD/cache"
  cat > "$ENVD/config/gtk-4.0/settings.ini" <<EOF
[Settings]
gtk-font-name=Inter 10
gtk-xft-antialias=1
gtk-xft-hinting=1
gtk-xft-hintstyle=hintslight
gtk-xft-rgba=none
EOF
  cat > "$ENVD/config/gtk-4.0/gtk.css" <<'EOF'
button:focus-visible, dropdown:focus-visible, dropdown:focus-visible > button, checkbutton:focus-visible, notebook tab:focus-visible, scale:focus-visible, switch:focus-visible, spinbutton:focus-visible { outline: none; outline-offset: 0; box-shadow: none; }
EOF
  echo '{"mru":["srv-app01.corp.example","rds-gw01.corp.example","fileserver.corp.example","dc01.corp.example"]}' > "$ENVD/config/rdspan/state.json"
}

# ---- X servers ------------------------------------------------------------------------
start_x() { # display size
  local n=${1#:}
  # A lock whose PID is gone is stale (remove it); a live one belongs to someone else.
  local lock=/tmp/.X${n}-lock sock=/tmp/.X11-unix/X${n} pid
  if [ -e "$lock" ]; then
    pid=$(tr -d ' \n' < "$lock" 2>/dev/null)
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      echo "display $1 is in use (X server PID $pid); set DISPLAY_BASE to another number"; exit 1
    fi
    rm -f "$lock" "$sock"
  elif [ -e "$sock" ]; then
    echo "display $1 has a socket but no lock file; set DISPLAY_BASE to another number"; exit 1
  fi
  Xvfb "$1" -screen 0 "${2}x24" -nolisten tcp -noreset >/dev/null 2>&1 & PIDS+=($!)
  for _ in $(seq 40); do [ -S "/tmp/.X11-unix/X${n}" ] && return 0; sleep 0.25; done
  echo "Xvfb $1 did not start"; exit 1
}
cat > "$WORK/ob-client.xml" <<'EOF'
<openbox_config xmlns="http://openbox.org/3.4/rc"><applications><application class="*"><decor>no</decor></application></applications></openbox_config>
EOF
cat > "$WORK/ob-remote.xml" <<'EOF'
<openbox_config xmlns="http://openbox.org/3.4/rc"><theme><name>Breeze-ob</name><titleLayout>NLIMC</titleLayout><font place="ActiveWindow"><name>Inter</name><size>10</size></font><font place="InactiveWindow"><name>Inter</name><size>10</size></font></theme></openbox_config>
EOF
start_x $MAIN $SIZE_MAIN; start_x $FULL $SIZE_FULL; start_x $REMOTE 1280x800
for d in $MAIN $FULL; do DISPLAY=$d openbox --config-file "$WORK/ob-client.xml" >/dev/null 2>&1 & PIDS+=($!); done
DISPLAY=$REMOTE openbox --config-file "$WORK/ob-remote.xml" >/dev/null 2>&1 & PIDS+=($!)

# ---- the remote desktop ---------------------------------------------------------------
cat > "$WORK/info.sh" <<'EOF'
#!/bin/bash
P='\033[1;36mandrew@srv-app01\033[0m:\033[1;34m~\033[0m$ '
printf "${P}fastfetch --compact\n"
printf '\033[1;36m   .--.      \033[0m \033[1;36mandrew\033[0m@\033[1;36msrv-app01\033[0m\n'
printf '\033[1;36m  |o_o |     \033[0m ----------------------\n'
printf '\033[1;36m  |:_/ |     \033[0m \033[1;33mOS\033[0m: Ubuntu 24.04.1 LTS x86_64\n'
printf '\033[1;36m //   \\ \\    \033[0m \033[1;33mKernel\033[0m: 6.8.0-48-generic\n'
printf '\033[1;36m(|     | )   \033[0m \033[1;33mUptime\033[0m: 14 days, 6 hours\n'
printf '\033[1;36m/'"'"'\\_   _/`\\   \033[0m \033[1;33mShell\033[0m: bash 5.2.21\n'
printf '\033[1;36m\\___)=(___/   \033[0m \033[1;33mCPU\033[0m: Intel(R) Xeon(R) E-2288G (8) @ 3.70GHz\n'
printf '              \033[1;33mMemory\033[0m: 6.1 GiB / 15.6 GiB (39%%)\n'
printf '              \033[1;33mDisk (/)\033[0m: 212 GiB / 480 GiB (44%%)\n'
printf '\033[40m   \033[41m   \033[42m   \033[43m   \033[44m   \033[45m   \033[46m   \033[47m   \033[0m\n'
printf "${P}systemctl status nginx --no-pager | head -4\n"
printf '\033[1;32m●\033[0m nginx.service - A high performance web server\n     Loaded: loaded (/lib/systemd/system/nginx.service; enabled)\n     Active: \033[1;32mactive (running)\033[0m since Mon 2026-11-17; 2 weeks ago\n   Main PID: 912 (nginx)\n'
printf "${P}"
exec sleep infinity
EOF
cat > "$WORK/top.sh" <<'EOF'
#!/bin/bash
cat <<'T'
top - 13:42:07 up 14 days,  6:11,  2 users,  load average: 0.42, 0.37, 0.31
Tasks: 187 total,   1 running, 186 sleeping,   0 stopped,   0 zombie
%Cpu(s):  4.1 us,  1.2 sy,  0.0 ni, 94.4 id,  0.2 wa,  0.0 hi,  0.1 si
MiB Mem :  15961.3 total,   5102.7 free,   6241.9 used,   4616.7 buff/cache

    PID USER      PR  NI    VIRT    RES    SHR S  %CPU  %MEM     TIME+ COMMAND
   1204 postgres  20   0 2412104 612340 211432 S   3.6   3.8  58:14.22 postgres
    912 www-data  20   0  145220  14980   9124 S   1.3   0.1   4:51.07 nginx
   2210 andrew    20   0 6841276 402112  98764 S   1.0   2.5  12:31.90 node
    731 root      20   0 1296024  71820  45812 S   0.7   0.4   9:02.55 containerd
      1 root      20   0  168540  13120   8472 S   0.0   0.1   0:21.44 systemd
   1587 redis     20   0  143212   9840   5612 S   0.0   0.1   3:10.02 redis-server
T
exec sleep infinity
EOF
chmod +x "$WORK/info.sh" "$WORK/top.sh"
convert -size 1280x800 radial-gradient:'#3b4a8c-#0f1530' \( -size 1280x800 gradient:'#00000000-#6a2c7a55' \) -composite "$WORK/wall.png"
(
  export DISPLAY=$REMOTE LANG=C.UTF-8 LC_ALL=C.UTF-8
  display -window root "$WORK/wall.png"
  xterm -u8 -T "andrew@srv-app01: ~" -geometry 80x18+50+30 -fa "JetBrains Mono" -fs 11 -bg '#1e1e2e' -fg '#cdd6f4' -cr '#f5e0dc' -b 12 -e "$WORK/info.sh" &
  xterm -u8 -T "top - srv-app01" -geometry 84x13+330+468 -fa "JetBrains Mono" -fs 10 -bg '#181825' -fg '#bac2de' -b 10 -e "$WORK/top.sh" &
)
sleep 2
if ss -ltn | grep -q ':3389 '; then
  echo "port 3389 is already in use; stop that server first (this script only stops what it started)"; exit 1
fi
(cd /tmp && DISPLAY=$REMOTE setsid sh -c 'echo $$ > "$1"; exec freerdp-shadow-cli3 /port:3389 /sam-file:"$2"' _ "$WORK/shadow.pid" "$SHADOW_SAM" >"$WORK/shadow.log" 2>&1 &)
# Record the pid first so cleanup stops the detached server on every exit path.
for _ in $(seq 20); do SHADOW_PID=$(cat "$WORK/shadow.pid" 2>/dev/null) && [ -n "$SHADOW_PID" ] && break; sleep 0.1; done
for _ in $(seq 20); do ss -ltn | grep -q ':3389 ' && break; sleep 0.5; done
ss -ltn | grep -q ':3389 ' || {
  echo "freerdp-shadow-cli3 is not listening on port 3389; last lines of its log:"
  tail -n 20 "$WORK/shadow.log" 2>/dev/null
  exit 1
}

# ---- client helpers -------------------------------------------------------------------
D=$MAIN
seed_drives() { # fixture directories for the demo drives of the "More..." dialog
  rm -rf "$WORK/drives"; mkdir -p "$WORK/drives/Backup/2026-11" "$WORK/drives/data/projects"
  echo "demo" > "$WORK/drives/Backup/2026-11/archive.tar.gz"
  echo "demo" > "$WORK/drives/Backup/notes.txt"
  echo "demo" > "$WORK/drives/data/report.csv"
  echo "demo" > "$WORK/drives/data/projects/readme.md"
}
stop_client() { # the client this script started, if any
  [ -n "$CLIENT_PID" ] && { kill "$CLIENT_PID" 2>/dev/null; wait "$CLIENT_PID" 2>/dev/null; }
  CLIENT_PID=''
}
launch() { # theme hosts(0/1) [args...]
  local theme=$1 hosts=$2; shift 2
  stop_client; sleep 0.7; seed_env
  [ "$hosts" = 1 ] || seed_drives
  cp "$BIN" "$WORK/rdspan-shots-client"
  DISPLAY=$D HOSTS=$hosts WORKDIR=$WORK HOME=$ENVD/home XDG_CONFIG_HOME=$ENVD/config XDG_DATA_HOME=$ENVD/data \
    XDG_CACHE_HOME=$ENVD/cache GTK_THEME=$theme GSETTINGS_BACKEND=memory NO_AT_BRIDGE=1 \
    unshare -m --propagation private bash -c '
      if [ "$HOSTS" = 1 ]; then
        printf "127.0.0.1 localhost\n127.0.0.1 srv-app01.corp.example srv-app01\n" > "$WORKDIR/hosts"
        mount --bind "$WORKDIR/hosts" /etc/hosts
      else # plausible drives for the "More..." dialog, only in this mount namespace
        set -e
        mount -t tmpfs tmpfs /media; mount -t tmpfs tmpfs /mnt   # mkdir below never reaches the host
        mkdir -p /media/andrew/Backup /mnt/data
        mount --bind "$WORKDIR/drives/Backup" /media/andrew/Backup
        mount --bind "$WORKDIR/drives/data" /mnt/data
        set +e
      fi
      exec "$@"' _ "$WORK/rdspan-shots-client" "$@" >"$WORK/client.log" 2>&1 &
  CLIENT_PID=$!
  W=$(waitwin '^Remote Desktop Connection$' 15) || { echo "no main window"; return 1; }
}
waitwin() { # name-regex timeout -> newest matching mapped window id
  local id
  for _ in $(seq $(($2 * 4))); do
    id=$(DISPLAY=$D xdotool search --onlyvisible --name "$1" 2>/dev/null | tail -1)
    [ -n "$id" ] && { echo "$id"; return 0; }
    sleep 0.25
  done
  return 1
}
other_main() { # id of a visible "Remote Desktop Connection" window other than $1
  local id
  for _ in $(seq 60); do
    id=$(DISPLAY=$D xdotool search --onlyvisible --name '^Remote Desktop Connection$' | grep -vx "$1" | tail -1)
    [ -n "$id" ] && { echo "$id"; return 0; }; sleep 0.25
  done; return 1
}
xd() { DISPLAY=$D xdotool "$@"; }
click() { xd mousemove --window "$1" "$2" "$3" click 1; sleep 0.7; }   # window x y
typ()   { xd type --delay 25 -- "$1"; sleep 0.3; }
cap()   { # name window-id
  DISPLAY=$D timeout 20 import -window "$2" "$OUT/$1.png" || { echo "capture of $1 failed"; exit 1; }
  echo "  $1: $(identify -format '%wx%h' "$OUT/$1.png")"
}
fill_general() { # window computer user
  click "$1" 330 257; typ "$3"; click "$1" 330 217; typ "$2"
}
tab() { case $2 in general) x=57;; display) x=136;; local) x=243;; experience) x=363;; advanced) x=462;; esac; click "$1" $x 107; }
slider_1280x800() { # on the Display tab: End, then 8 steps left (Full Screen -> 1280 by 800)
  click "$1" 530 243; xd key End; for _ in 1 2 3 4 5 6 7 8; do xd key Left; sleep 0.15; done
}

if [ "${ONLY:-all}" = all ]; then
# ---- 1. dialogs (dark) ----------------------------------------------------------------
D=$MAIN
echo "dialogs (dark)"
launch Adwaita:dark 0 || exit 1
fill_general "$W" srv-app01.corp.example 'CORP\andrew'
cap dialog-general "$W"
tab "$W" display;     cap dialog-display "$W"
tab "$W" local;       cap dialog-local-resources "$W"
click "$W" 60 510; M=$(waitwin '^Local devices and resources$' 5)
click "$M" 25 99; click "$M" 40 129; cap local-devices "$M"; click "$M" 391 383
tab "$W" experience;  cap dialog-experience "$W"
tab "$W" advanced;    cap dialog-advanced "$W"
click "$W" 86 412; G=$(waitwin '^RD Gateway Server Settings$' 5)
click "$G" 37 95; click "$G" 285 131; typ rds-gw01.corp.example; cap gateway-settings "$G"; click "$G" 328 404
tab "$W" general
click "$W" 75 590; sleep 1; click "$W" 300 166; xd key End; sleep 0.3
cap dialog-compact "$W"

# ---- 2. dialog (light) ----------------------------------------------------------------
echo "dialog (light)"
launch Adwaita 0 || exit 1
fill_general "$W" srv-app01.corp.example 'CORP\andrew'
cap dialog-general-light "$W"

# ---- 3. consent dialog for an .rdp file -----------------------------------------------
echo "consent"
printf 'full address:s:srv-app01.corp.example\r\nusername:s:CORP\\andrew\r\nscreen mode id:i:1\r\ndesktopwidth:i:1280\r\ndesktopheight:i:800\r\n' > "$WORK/srv-app01.rdp"
launch Adwaita:dark 0 "$WORK/srv-app01.rdp" || exit 1
sleep 1; click "$W" 480 60
cap consent-dialog "$W"
stop_client

fi
# ---- 4. credentials, certificate trust, windowed session (dark, then light) -----------
session() { # theme suffix
  launch "$1" 1 || return 1
  fill_general "$W" srv-app01.corp.example "$SHADOW_USER"
  tab "$W" display; slider_1280x800 "$W"
  tab "$W" general
  click "$W" 455 590
  CR=$(waitwin '^Windows Security$|credentials' 10) || { echo "no credentials window"; return 1; }
  if [ "$2" = "" ]; then   # credentials shot: the displayed account, then the real one
    click "$CR" 280 96; xd key ctrl+a; typ 'CORP\andrew'; click "$CR" 280 138; typ 'hunter2hunter2'
    cap credentials "$CR"
    click "$CR" 280 96; xd key ctrl+a; typ "$SHADOW_USER"
  fi
  click "$CR" 280 138; xd key ctrl+a; typ "$SHADOW_PASSWORD"; xd key Return
  sleep 1; T=$(other_main "$W") || { echo "no certificate window"; return 1; }
  [ "$2" = "" ] && cap certificate-trust "$T"
  click "$T" 512 274
  S=$(waitwin ' - Remote Desktop Connection$' 15) || { echo "no session window"; return 1; }
  xd windowsize "$S" 1292 862; sleep 2   # fit the 1280x800 remote desktop: no scrollbars
  sleep 12   # let the remote screen arrive (the shadow server sends it in strips)
  cap "session-windowed$2" "$S"
}
echo "session dark";  session Adwaita:dark "" || exit 1
echo "session light"; session Adwaita -light || exit 1

# ---- 5. full screen with the connection bar -------------------------------------------
echo "full screen"
D=$FULL
launch Adwaita:dark 1 || exit 1
fill_general "$W" srv-app01.corp.example "$SHADOW_USER"
click "$W" 455 590
CR=$(waitwin '^Windows Security$|credentials' 10) || { echo "no credentials window"; exit 1; }
click "$CR" 280 138; typ "$SHADOW_PASSWORD"; xd key Return
sleep 2; T=$(other_main "$W") || { echo "no certificate window"; exit 1; }
click "$T" 512 274
sleep 14
xd mousemove 640 2; sleep 1
DISPLAY=$D import -window root "$OUT/session-connection-bar.png" || { echo "capture of session-connection-bar failed"; exit 1; }
echo "  session-connection-bar: $(identify -format '%wx%h' "$OUT/session-connection-bar.png")"
stop_client

# ---- 6. size optimisation (lossless only; no PNG is ever colour-quantised) -----------
# Every shot stays truecolour. Session shots may be up to 700 KB (RemoteFX noise over the
# wallpaper), everything else stays far below that. If a session shot is still over budget,
# make the remote wallpaper cheaper to compress instead of quantising.
BUDGET_SESSION=700000
for f in "$OUT"/*.png; do
  convert "$f" -strip -define png:compression-level=9 "$f"
done
if command -v optipng >/dev/null; then optipng -quiet -o5 "$OUT"/*.png; fi
rc=0
for f in "$OUT"/*.png; do
  limit=300000; case $(basename "$f") in session-*) limit=$BUDGET_SESSION;; esac
  [ "$(stat -c %s "$f")" -le $limit ] || { echo "WARNING: $f exceeds $limit bytes"; rc=1; }
done
ls -l "$OUT"
exit $rc
