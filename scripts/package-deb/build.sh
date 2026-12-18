#!/usr/bin/env bash
#
# Build a reproducible Ubuntu .deb for RustPad.
#
# Usage:
#   scripts/package-deb/build.sh --binary FILE --version VERSION --output-dir DIR
#
# Output:
#   DIR/rustpad_VERSION_amd64.deb
#
# The supplied executable is copied byte for byte to /usr/bin/rustpad.  The
# package contains the installed desktop launcher, application icon, copyright,
# changelog, build identity metadata and a dependency-complete control file.
# No maintainer scripts are installed, so removing or purging the package never
# touches user profiles under XDG_STATE_HOME / XDG_CONFIG_HOME / HOME.
set -euo pipefail
umask 022
export LC_ALL=C
export TZ=UTC

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/../.." && pwd -P)"
PACKAGING_DIR="$REPO_ROOT/packaging/deb"
BUILD_EPOCH_DEFAULT=1704067200

usage() {
    cat <<'EOF'
Usage: scripts/package-deb/build.sh --binary FILE --version VERSION --output-dir DIR

Build a reproducible RustPad amd64 package for Ubuntu 24.04 LTS and newer.
  --binary FILE      verified rustpad executable to embed byte for byte
  --version VERSION  Debian version (must start with a digit, e.g. 1.0.0)
  --output-dir DIR   directory for rustpad_VERSION_amd64.deb
EOF
}

die() {
    echo "build.sh: error: $*" >&2
    exit 1
}

BINARY=""
VERSION=""
OUTPUT_DIR=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --binary)
            [[ $# -ge 2 ]] || die "--binary requires a value"
            BINARY="$2"
            shift 2
            ;;
        --version)
            [[ $# -ge 2 ]] || die "--version requires a value"
            VERSION="$2"
            shift 2
            ;;
        --output-dir)
            [[ $# -ge 2 ]] || die "--output-dir requires a value"
            OUTPUT_DIR="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            die "unknown argument: $1"
            ;;
    esac
done

[[ -n "$BINARY" ]] || die "--binary is required"
[[ -n "$VERSION" ]] || die "--version is required"
[[ -n "$OUTPUT_DIR" ]] || die "--output-dir is required"

case "$VERSION" in
    [0-9]*) ;;
    *) die "version must start with a digit: $VERSION" ;;
esac
case "$VERSION" in
    *[!0-9A-Za-z.+:~-]*) die "version contains unsupported characters: $VERSION" ;;
esac

[[ -f "$BINARY" ]] || die "binary not found or not a regular file: $BINARY"
[[ -r "$BINARY" ]] || die "binary is not readable: $BINARY"
[[ -s "$BINARY" ]] || die "binary is empty: $BINARY"

BINARY_DIR="$(cd -- "$(dirname -- "$BINARY")" && pwd -P)"
BINARY_PATH="$BINARY_DIR/$(basename -- "$BINARY")"

for required in \
    "$PACKAGING_DIR/control.in" \
    "$PACKAGING_DIR/copyright" \
    "$REPO_ROOT/resources/desktop/io.github.rustpad.RustPad.desktop" \
    "$REPO_ROOT/resources/desktop/io.github.rustpad.RustPad.svg"; do
    [[ -f "$required" ]] || die "missing packaging input: $required"
done

command -v dpkg-deb >/dev/null 2>&1 || die "dpkg-deb is required (install dpkg-dev)"
command -v sha256sum >/dev/null 2>&1 || die "sha256sum is required"
command -v gzip >/dev/null 2>&1 || die "gzip is required"

BUILD_EPOCH="${SOURCE_DATE_EPOCH:-$BUILD_EPOCH_DEFAULT}"
case "$BUILD_EPOCH" in
    ''|*[!0-9]*) die "SOURCE_DATE_EPOCH must be a non-negative integer" ;;
esac
CHANGELOG_DATE="$(date -u -d "@$BUILD_EPOCH" -R)"

mkdir -p -- "$OUTPUT_DIR"
OUTPUT_DIR="$(cd -- "$OUTPUT_DIR" && pwd -P)"
DEB_NAME="rustpad_${VERSION}_amd64.deb"
FINAL_PATH="$OUTPUT_DIR/$DEB_NAME"

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/rustpad-deb.XXXXXX")"
trap 'rm -rf -- "$STAGE"' EXIT
ROOT="$STAGE/root"

mkdir -p -- \
    "$ROOT/usr/bin" \
    "$ROOT/usr/share/applications" \
    "$ROOT/usr/share/icons/hicolor/scalable/apps" \
    "$ROOT/usr/share/doc/rustpad"

# Preserve the verified executable byte for byte.
install -m 0755 -- "$BINARY_PATH" "$ROOT/usr/bin/rustpad"
install -m 0644 -- \
    "$REPO_ROOT/resources/desktop/io.github.rustpad.RustPad.desktop" \
    "$ROOT/usr/share/applications/io.github.rustpad.RustPad.desktop"
install -m 0644 -- \
    "$REPO_ROOT/resources/desktop/io.github.rustpad.RustPad.svg" \
    "$ROOT/usr/share/icons/hicolor/scalable/apps/io.github.rustpad.RustPad.svg"
install -m 0644 -- "$PACKAGING_DIR/copyright" "$ROOT/usr/share/doc/rustpad/copyright"

BINARY_SHA256="$(sha256sum -- "$ROOT/usr/bin/rustpad" | awk '{print $1}')"
{
    echo "Package: rustpad"
    echo "Version: $VERSION"
    echo "Architecture: amd64"
    echo "Target: ubuntu-24.04-amd64"
    echo "Binary-SHA256: $BINARY_SHA256"
} > "$ROOT/usr/share/doc/rustpad/build-info"
chmod 0644 "$ROOT/usr/share/doc/rustpad/build-info"

{
    echo "rustpad ($VERSION) stable; urgency=medium"
    echo
    echo "  * RustPad $VERSION Ubuntu amd64 package."
    echo
    echo " -- RustPad Maintainers <maintainers@rustpad.invalid>  $CHANGELOG_DATE"
} > "$STAGE/changelog.Debian"
gzip -9n -c "$STAGE/changelog.Debian" > "$ROOT/usr/share/doc/rustpad/changelog.Debian.gz"
chmod 0644 "$ROOT/usr/share/doc/rustpad/changelog.Debian.gz"

INSTALLED_SIZE="$(du --apparent-size -sk "$ROOT" | awk '{print $1}')"
mkdir -p -- "$ROOT/DEBIAN"
sed \
    -e "s|@VERSION@|$VERSION|g" \
    -e "s|@INSTALLED_SIZE@|$INSTALLED_SIZE|g" \
    -e "s|@BINARY_SHA256@|$BINARY_SHA256|g" \
    "$PACKAGING_DIR/control.in" > "$ROOT/DEBIAN/control"
chmod 0644 "$ROOT/DEBIAN/control"

# Normalise ownership, modes and timestamps so identical inputs produce the
# same archive bytes on every run and host filesystem.
find "$ROOT" -type d -exec chmod 0755 {} +
find "$ROOT" -type f -exec chmod go-w {} +
find "$ROOT" -exec touch -h -d "@$BUILD_EPOCH" {} +

TEMP_DEB="$STAGE/$DEB_NAME"
export SOURCE_DATE_EPOCH="$BUILD_EPOCH"
if ! dpkg-deb --root-owner-group -Zxz -z9 --build "$ROOT" "$TEMP_DEB" >/dev/null; then
    die "dpkg-deb failed"
fi
[[ -s "$TEMP_DEB" ]] || die "dpkg-deb did not produce a package"

mv -f -- "$TEMP_DEB" "$FINAL_PATH"
printf '%s\n' "$FINAL_PATH"
