#!/usr/bin/env bash
# Build an Ubuntu/Debian package: dist/mdglass_<version>-<rev>_<arch>.deb
# Needs only dpkg-dev tools (dpkg-deb, dpkg-shlibdeps) and cargo.
#   MAINTAINER="Name <email>"  override the Maintainer field
#   DEB_REVISION=N             package revision (default: from debian/changelog)
#   MDGLASS_BIN=/path          package a prebuilt compatibility-target binary
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION="$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)"
DEB_FULL="$(dpkg-parsechangelog -S Version)"
DEB_UPSTREAM="${DEB_FULL%-*}"
if [ "$VERSION" != "$DEB_UPSTREAM" ]; then
    echo "build-deb: Cargo.toml version ($VERSION) != debian/changelog upstream ($DEB_UPSTREAM)" >&2
    exit 1
fi
REVISION="${DEB_REVISION:-${DEB_FULL##*-}}"
ARCH="$(dpkg --print-architecture)"
MAINTAINER="${MAINTAINER:-Rafal Okninski <hpn777@gmail.com>}"
PKG="mdglass_${VERSION}-${REVISION}_${ARCH}"

if [ -n "${MDGLASS_BIN:-}" ]; then
    BIN="$(realpath "$MDGLASS_BIN")"
    [ -x "$BIN" ] || { echo "build-deb: MDGLASS_BIN is not executable: $BIN" >&2; exit 1; }
else
    cargo build --release --locked
    TARGET_DIR="$(cargo metadata --no-deps --format-version 1 | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | head -1)"
    BIN="$TARGET_DIR/release/mdglass"
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
ROOT="$WORK/$PKG"

install -Dm755 "$BIN" "$ROOT/usr/bin/mdglass"
install -Dm644 packaging/mdglass.1 "$ROOT/usr/share/man/man1/mdglass.1"
gzip -9n "$ROOT/usr/share/man/man1/mdglass.1"
install -Dm644 debian/copyright "$ROOT/usr/share/doc/mdglass/copyright"
install -Dm644 debian/changelog "$ROOT/usr/share/doc/mdglass/changelog.Debian"
gzip -9n "$ROOT/usr/share/doc/mdglass/changelog.Debian"
install -Dm644 README.md "$ROOT/usr/share/doc/mdglass/README.md"
# the README points at the diagram demo; ship it so the pointer lands
install -Dm644 examples/diagrams.md "$ROOT/usr/share/doc/mdglass/examples/diagrams.md"
for s in examples/screenshots/*.png; do
    install -Dm644 "$s" "$ROOT/usr/share/doc/mdglass/examples/screenshots/$(basename "$s")"
done
install -Dm644 packaging/io.github.hpn777.MdGlass.metainfo.xml "$ROOT/usr/share/metainfo/io.github.hpn777.MdGlass.metainfo.xml"
install -Dm644 packaging/io.github.hpn777.MdGlass.svg "$ROOT/usr/share/icons/hicolor/scalable/apps/io.github.hpn777.MdGlass.svg"
# GNOME preview is the visible "Open With" app; the terminal pager stays as a
# hidden alternative. desktop-file-utils triggers refresh the cache on install.
install -Dm644 packaging/io.github.hpn777.MdGlass.desktop "$ROOT/usr/share/applications/io.github.hpn777.MdGlass.desktop"
install -Dm644 packaging/mdglass-terminal.desktop "$ROOT/usr/share/applications/mdglass-terminal.desktop"

# Shared-library dependencies, computed from the binary
mkdir -p "$WORK/shlibs/debian"
printf 'Source: mdglass\n\nPackage: mdglass\nArchitecture: any\n' > "$WORK/shlibs/debian/control"
SHLIBS_OUT="$(cd "$WORK/shlibs" && dpkg-shlibdeps -O "$ROOT/usr/bin/mdglass")"
DEPENDS="$(printf '%s\n' "$SHLIBS_OUT" | sed -n 's/^shlibs:Depends=//p')"
[ -n "$DEPENDS" ] || { echo "build-deb: dpkg-shlibdeps found no dependencies" >&2; exit 1; }

mkdir -p "$ROOT/DEBIAN"
# Recommends: the GUI/PDF stack loads libraries at runtime (dlopen), so
# dpkg-shlibdeps cannot see them. librsvg2-common supplies the gdk-pixbuf SVG loader.
cat > "$ROOT/DEBIAN/control" <<EOF
Package: mdglass
Version: ${VERSION}-${REVISION}
Architecture: ${ARCH}
Maintainer: ${MAINTAINER}
Homepage: https://github.com/hpn777/mdglass
Installed-Size: $(du -sk --exclude=DEBIAN "$ROOT" | cut -f1)
Depends: ${DEPENDS}
Recommends: libgtk-4-1, libadwaita-1-0, libcairo2, libpango-1.0-0, libpangocairo-1.0-0, librsvg2-2, librsvg2-common, fonts-dejavu-core
Section: text
Priority: optional
Description: fast markdown viewer: terminal pager and GNOME preview
 mdglass renders markdown in the terminal with colors, tables, highlighted
 code blocks, Mermaid box art and clickable links in a built-in less-style
 pager with search; piped output is plain, word-wrapped text. mdglass --gui
 opens a native GNOME (GTK4/libadwaita) preview window with vector diagrams,
 find, zoom, live reload, native printing and paginated PDF export.
 .
 The GNOME and PDF libraries are loaded at runtime, so the terminal viewer
 works without them.
EOF
(cd "$ROOT" && find usr -type f -exec md5sum {} + | sort -k2) > "$ROOT/DEBIAN/md5sums"
chmod 644 "$ROOT/DEBIAN/control" "$ROOT/DEBIAN/md5sums"

mkdir -p dist
dpkg-deb --root-owner-group -Zxz --build "$ROOT" "dist/$PKG.deb" >/dev/null
echo "dist/$PKG.deb"
