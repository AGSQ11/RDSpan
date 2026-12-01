#!/usr/bin/env bash
# Package a built RDSpan binary as an AppImage and a tar.gz.
#
# Usage: scripts/package-linux.sh VERSION ARCH [BINARY] [OUTDIR]
#   VERSION  used in file names, e.g. 0.1.0
#   ARCH     x86_64 or aarch64
#   BINARY   default target/release/rdspan
#   OUTDIR   default dist/
# Environment:
#   TOOLS_DIR            where linuxdeploy & co are cached (default ./.tools)
#   GLIBC_MAX            highest glibc symbol version allowed (default 2.35)
#   GLIBC_REPORT_ONLY=1  print the glibc maximum but do not fail (local dry runs)
#
# Needs: the -dev packages used by the build, dpkg-dev, file, curl, librsvg2-common,
# adwaita-icon-theme, libfuse2 (or APPIMAGE_EXTRACT_AND_RUN=1, which this script sets).
set -euo pipefail

VERSION=${1:?version}
ARCH=${2:?arch (x86_64|aarch64)}
BIN=${3:-target/release/rdspan}
OUT=${4:-dist}

# Pinned tool versions. The gtk plugin has no releases: it is pinned by commit and the
# script is checked against a SHA-256.
LINUXDEPLOY_VERSION=1-alpha-20250213-2
APPIMAGETOOL_VERSION=1.9.1
GTK_PLUGIN_COMMIT=7a3fbc31a9e5075073ff8790f26effbac5f84453
GTK_PLUGIN_SHA256=b0f4cbc684a0103a9651f0955b635eaea0096b3a66c0f5a2c2aa337960375171
GLIBC_MAX=${GLIBC_MAX:-2.35}
APPID=io.github.agsq11.rdspan

case "$ARCH" in
  x86_64 | aarch64) ;;
  *) echo "unsupported ARCH $ARCH" >&2; exit 2 ;;
esac

ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
TOOLS=$(realpath -m "${TOOLS_DIR:-$ROOT/.tools}")
OUT=$(realpath -m "$OUT")
BIN=$(realpath "$BIN")
mkdir -p "$TOOLS" "$OUT"
export APPIMAGE_EXTRACT_AND_RUN=1   # no FUSE needed to run linuxdeploy / appimagetool

# SHA-256 of every downloaded tool, per architecture (a mismatch fails the build).
case "$ARCH" in
  x86_64)
    LINUXDEPLOY_SHA256=4648f278ab3ef31f819e67c30d50f462640e5365a77637d7e6f2ad9fd0b4522a
    APPIMAGETOOL_SHA256=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
    RUNTIME_SHA256=617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46
    ;;
  aarch64)
    LINUXDEPLOY_SHA256=06706ac8189797dccd36bd384105892cb5e6e71f784f4df526cc958adc223cd6
    APPIMAGETOOL_SHA256=f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158
    RUNTIME_SHA256=9a72a744d221576c9347ec074243acc5c3c7568896b12714e0e82e9f0bf47900
    ;;
esac

fetch() { # url dest sha256
  [ -s "$2" ] || curl -fsSL --retry 5 --retry-delay 5 --retry-all-errors -o "$2" "$1"
  echo "$3  $2" | sha256sum -c -
}

# --- glibc floor -------------------------------------------------------------------
max_glibc() { # file... -> highest GLIBC_x.y referenced by the dynamic symbol tables
  local f
  for f in "$@"; do
    objdump -T "$f" 2>/dev/null || true
  done | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -V | tail -n1
}
check_glibc() { # label file...
  local label=$1; shift
  local got
  got=$(max_glibc "$@")
  echo "glibc: max version needed by $label: ${got:-none} (limit $GLIBC_MAX)"
  if [ -n "$got" ] && [ "$(printf '%s\n%s\n' "$got" "$GLIBC_MAX" | sort -V | tail -n1)" != "$GLIBC_MAX" ]; then
    if [ "${GLIBC_REPORT_ONLY:-0}" = 1 ]; then
      echo "glibc: above the limit, ignored (GLIBC_REPORT_ONLY=1)"
    else
      echo "error: $label needs GLIBC_$got, newer than GLIBC_$GLIBC_MAX" >&2
      exit 1
    fi
  fi
}

echo "== binary =="
file "$BIN"
ldd "$BIN"
check_glibc "rdspan binary" "$BIN"

# --- tar.gz ------------------------------------------------------------------------
echo "== tar.gz =="
TAR_NAME=rdspan-$VERSION-linux-$ARCH
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
T=$STAGE/$TAR_NAME
install -Dm755 "$BIN" "$T/bin/rdspan"
install -Dm644 "data/$APPID.desktop" "$T/share/applications/$APPID.desktop"
install -Dm644 "data/$APPID.xml" "$T/share/mime/packages/$APPID.xml"
install -Dm644 "data/$APPID.metainfo.xml" "$T/share/metainfo/$APPID.metainfo.xml"
install -Dm644 "data/icons/$APPID.svg" "$T/share/icons/hicolor/scalable/apps/$APPID.svg"
for s in 48 128 256; do
  install -Dm644 "data/icons/$APPID-$s.png" "$T/share/icons/hicolor/${s}x${s}/apps/$APPID.png"
done
install -Dm644 LICENSE "$T/LICENSE"
install -Dm644 README.md "$T/README.md"
tar -C "$STAGE" -czf "$OUT/$TAR_NAME.tar.gz" "$TAR_NAME"
tar -tzf "$OUT/$TAR_NAME.tar.gz"

# --- AppImage ----------------------------------------------------------------------
echo "== AppImage =="
fetch "https://github.com/linuxdeploy/linuxdeploy/releases/download/$LINUXDEPLOY_VERSION/linuxdeploy-$ARCH.AppImage" "$TOOLS/linuxdeploy" "$LINUXDEPLOY_SHA256"
fetch "https://github.com/AppImage/appimagetool/releases/download/$APPIMAGETOOL_VERSION/appimagetool-$ARCH.AppImage" "$TOOLS/appimagetool" "$APPIMAGETOOL_SHA256"
fetch "https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gtk/$GTK_PLUGIN_COMMIT/linuxdeploy-plugin-gtk.sh" "$TOOLS/linuxdeploy-plugin-gtk.sh" "$GTK_PLUGIN_SHA256"
# The AppImage runtime (type2-runtime has only a rolling `continuous` release, so it is
# pinned by hash; when upstream replaces it this check fails and the hash needs a bump).
fetch "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-$ARCH" "$TOOLS/runtime-$ARCH" "$RUNTIME_SHA256"
chmod +x "$TOOLS/linuxdeploy" "$TOOLS/appimagetool" "$TOOLS/linuxdeploy-plugin-gtk.sh"
export PATH="$TOOLS:$PATH"

APPDIR=$STAGE/AppDir
install -Dm755 "$BIN" "$APPDIR/usr/bin/rdspan"
install -Dm644 "data/$APPID.xml" "$APPDIR/usr/share/mime/packages/$APPID.xml"
install -Dm644 "data/$APPID.metainfo.xml" "$APPDIR/usr/share/metainfo/$APPID.metainfo.xml"
install -Dm644 "data/icons/$APPID.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/$APPID.svg"
for s in 48 128 256; do
  install -Dm644 "data/icons/$APPID-$s.png" "$APPDIR/usr/share/icons/hicolor/${s}x${s}/apps/$APPID.png"
done

# Icon theme: the plugin does not copy one. Adwaita carries the symbolic icons GTK4 uses.
if [ -d /usr/share/icons/Adwaita ]; then
  mkdir -p "$APPDIR/usr/share/icons"
  cp -a /usr/share/icons/Adwaita "$APPDIR/usr/share/icons/"
else
  echo "warning: /usr/share/icons/Adwaita missing (install adwaita-icon-theme); symbolic icons will be absent" >&2
fi

# GIO modules (dconf settings backend, TLS/proxy modules when installed), found through
# GIO_EXTRA_MODULES; their own dependencies are deployed by --deploy-deps-only.
GIO_MODDIR=$(pkg-config --variable=giomoduledir gio-2.0 || true)
if [ -n "$GIO_MODDIR" ] && ls "$GIO_MODDIR"/*.so >/dev/null 2>&1; then
  mkdir -p "$APPDIR/usr/lib/gio/modules"
  cp -a "$GIO_MODDIR"/*.so "$APPDIR/usr/lib/gio/modules/"
  DEPS_ONLY=(--deploy-deps-only="$APPDIR/usr/lib/gio/modules")
else
  DEPS_ONLY=()
fi

# Runs after the plugin's own hook (apprun-hooks/ is sourced in name order). The plugin
# forces GDK_BACKEND=x11; here GTK may use X11 and fall back to Wayland, and
# RDSPAN_GDK_BACKEND overrides it, e.g. RDSPAN_GDK_BACKEND=wayland or =x11.
mkdir -p "$APPDIR/apprun-hooks"
cat > "$APPDIR/apprun-hooks/rdspan.sh" <<'HOOK'
export GIO_EXTRA_MODULES="$APPDIR/usr/lib/gio/modules"
export GDK_BACKEND="${RDSPAN_GDK_BACKEND:-x11,wayland}"
HOOK

# DEPLOY_GTK_VERSION=4: the plugin (see its `case "$DEPLOY_GTK_VERSION"` block) installs
# GTK 4 modules, schemas, typelibs and pixbuf loaders, and writes the AppRun hook that
# sets GTK_PATH, GSETTINGS_SCHEMA_DIR and GDK_PIXBUF_MODULE_FILE.
export DEPLOY_GTK_VERSION=4
linuxdeploy --appdir "$APPDIR" \
  --executable "$APPDIR/usr/bin/rdspan" \
  --desktop-file "data/$APPID.desktop" \
  --icon-file "data/icons/$APPID-256.png" --icon-filename "$APPID" \
  --plugin gtk "${DEPS_ONLY[@]}"

# Icons of the app also live in hicolor (installed above); AppRun comes from linuxdeploy.
test -x "$APPDIR/AppRun"
# Every shared object below usr/ (bundled libs, gtk-4.0 modules, pixbuf loaders, GIO modules).
mapfile -d '' BUNDLED < <(find "$APPDIR/usr" -type f \( -name '*.so' -o -name '*.so.*' \) -print0)
check_glibc "bundled files (${#BUNDLED[@]} libraries)" "$APPDIR/usr/bin/rdspan" "${BUNDLED[@]}"

APPIMAGE=$OUT/rdspan-$VERSION-$ARCH.AppImage
env ARCH="$ARCH" appimagetool --no-appstream --runtime-file "$TOOLS/runtime-$ARCH" "$APPDIR" "$APPIMAGE"
chmod +x "$APPIMAGE"

echo "== smoke test =="
"$APPIMAGE" --appimage-extract-and-run --version

echo "== results =="
ls -l "$OUT"
