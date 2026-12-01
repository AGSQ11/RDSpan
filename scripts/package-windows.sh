#!/usr/bin/env bash
# Bundle rdspan.exe with its GTK4 runtime into a zip. Run inside an MSYS2 UCRT64 shell.
#
# Usage: scripts/package-windows.sh VERSION [EXE] [OUTDIR]
#
# Layout (the GTK stack finds share/ and lib/ relative to the DLLs in bin/):
#   rdspan-VERSION-windows-x86_64/
#     bin/rdspan.exe  bin/*.dll
#     share/glib-2.0/schemas  share/icons/{Adwaita,hicolor}
#     lib/gdk-pixbuf-2.0/2.10.0/{loaders,loaders.cache}
#     etc/gtk-4.0 (when the package has one)
#     LICENSE  README.md
set -euo pipefail

VERSION=${1:?version}
EXE=${2:-target/release/rdspan.exe}
OUT=${3:-dist}
APPID=io.github.agsq11.rdspan
PREFIX=${MINGW_PREFIX:-/ucrt64}

ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
mkdir -p "$OUT"
OUT=$(realpath "$OUT")
EXE=$(realpath "$EXE")
NAME=rdspan-$VERSION-windows-x86_64
D=$OUT/$NAME
rm -rf "$D"
mkdir -p "$D/bin" "$D/share" "$D/lib"

# DLLs in $PREFIX/bin that `bin` (a binary) needs, transitively. ntldd prints
# `name.dll => C:\msys64\ucrt64\bin\name.dll (0x...)`; Windows system DLLs live elsewhere
# and are skipped.
deps() {
  ntldd -R "$@" | awk '$3 != "" && $3 != "not" { print $3 }' | while read -r p; do
    u=$(cygpath -u "$p")
    case "$u" in "$PREFIX"/bin/*.dll) echo "$u" ;; esac
  done | sort -u
}

install -m755 "$EXE" "$D/bin/rdspan.exe"

# GDK-Pixbuf loaders and their dependencies.
PIXBUF_SRC=$PREFIX/lib/gdk-pixbuf-2.0/2.10.0
mkdir -p "$D/lib/gdk-pixbuf-2.0/2.10.0"
cp -a "$PIXBUF_SRC/loaders" "$D/lib/gdk-pixbuf-2.0/2.10.0/"
shopt -s nullglob
LOADERS=("$D"/lib/gdk-pixbuf-2.0/2.10.0/loaders/*.dll)
shopt -u nullglob
if [ "${#LOADERS[@]}" -eq 0 ]; then
  echo "error: no gdk-pixbuf loaders found in $PIXBUF_SRC/loaders" >&2
  exit 1
fi

# Copy the DLLs. Loaders sit outside bin/, so their deps are resolved against the
# original tree and copied into bin/.
{ deps "$EXE"; deps "${LOADERS[@]}"; } | sort -u | while read -r dll; do
  cp -n "$dll" "$D/bin/"
done
# GLib starts child processes (for example the file chooser and URI handlers) through this
# helper, which it looks for next to the DLLs.
for h in "$PREFIX"/bin/gspawn-win64-helper*.exe; do
  if [ -f "$h" ]; then cp -n "$h" "$D/bin/"; fi
done

# loaders.cache with module paths relative to the prefix (gdk-pixbuf resolves them against
# the location of its DLL, so they must not contain the build machine's paths). The query
# tool needs the loaders' dependencies on PATH, which the MSYS2 shell provides.
LD=$D/lib/gdk-pixbuf-2.0/2.10.0/loaders
gdk-pixbuf-query-loaders "$LD"/*.dll \
  | sed 's|^"\(.*[/\\]\)\([^/\\"]*\.dll\)"$|"lib\\\\gdk-pixbuf-2.0\\\\2.10.0\\\\loaders\\\\\2"|' \
  > "$D/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"
# shellcheck disable=SC1003  # the backslashes are literal
grep -qF 'loaders\\' "$D/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache" \
  || { echo "error: loaders.cache has no relative module paths" >&2; exit 1; }

# GSettings schemas, compiled.
mkdir -p "$D/share/glib-2.0/schemas"
cp "$PREFIX"/share/glib-2.0/schemas/*.xml "$D/share/glib-2.0/schemas/" 2>/dev/null || true
cp "$PREFIX"/share/glib-2.0/schemas/*.override "$D/share/glib-2.0/schemas/" 2>/dev/null || true
glib-compile-schemas "$D/share/glib-2.0/schemas"

# Icons: Adwaita (symbolic icons GTK4 draws), hicolor and the app icon.
mkdir -p "$D/share/icons"
for theme in Adwaita hicolor; do
  if [ -d "$PREFIX/share/icons/$theme" ]; then cp -a "$PREFIX/share/icons/$theme" "$D/share/icons/"; fi
done
install -Dm644 "data/icons/$APPID.svg" "$D/share/icons/hicolor/scalable/apps/$APPID.svg"
for s in 48 128 256; do
  install -Dm644 "data/icons/$APPID-$s.png" "$D/share/icons/hicolor/${s}x${s}/apps/$APPID.png"
done

# GTK 4 configuration, when the package ships any.
if [ -d "$PREFIX/etc/gtk-4.0" ]; then
  mkdir -p "$D/etc"
  cp -a "$PREFIX/etc/gtk-4.0" "$D/etc/"
fi

install -m644 LICENSE "$D/LICENSE"
install -m644 README.md "$D/README.md"

echo "bundle contents:"
( cd "$D" && find . -maxdepth 2 | sort | head -80 )
echo "DLLs in bin: $(find "$D/bin" -name "*.dll" | wc -l)"

rm -f "$OUT/$NAME.zip"
( cd "$OUT" && zip -qr -9 "$NAME.zip" "$NAME" )
ls -l "$OUT/$NAME.zip"
