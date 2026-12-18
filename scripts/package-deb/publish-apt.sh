#!/usr/bin/env bash
#
# Build and sign a flat RustPad APT repository.
#
# Usage:
#   scripts/package-deb/publish-apt.sh \
#     --packages-dir DIR --output-dir DIR --key-fingerprint FINGERPRINT
#
# Optional:
#   --base-uri URI   URI written into rustpad.sources / rustpad.list
#                    (defaults to file:OUTPUT_DIR for local staging)
#
# The signing key is read from the caller's GNUPGHOME.  RUSTPAD_APT_PASSPHRASE
# may supply a passphrase for a protected signing key without putting it on the
# command line.  Only public key material is copied into the output repository.
#
# Repository layout (flat):
#   OUTPUT/
#     pool/*.deb
#     Packages
#     Packages.gz
#     Release
#     Release.gpg
#     InRelease
#     rustpad-archive-keyring.gpg
#     rustpad-archive-keyring.asc
#     rustpad.sources
#     rustpad.list
#     repository.meta
set -euo pipefail
umask 022
export LC_ALL=C
export TZ=UTC

die() {
    echo "publish-apt.sh: error: $*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: scripts/package-deb/publish-apt.sh --packages-dir DIR --output-dir DIR \
         --key-fingerprint FINGERPRINT [--base-uri URI]

Create a flat signed APT repository with relative package paths:
  suite: ./ (flat), component: flat (omitted), package architecture: amd64.
The output contains Packages, Packages.gz, Release, Release.gpg and InRelease.
EOF
}

PACKAGES_DIR=""
OUTPUT_DIR=""
KEY_FINGERPRINT=""
BASE_URI=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --packages-dir)
            [[ $# -ge 2 ]] || die "--packages-dir requires a value"
            PACKAGES_DIR="$2"
            shift 2
            ;;
        --output-dir)
            [[ $# -ge 2 ]] || die "--output-dir requires a value"
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --key-fingerprint)
            [[ $# -ge 2 ]] || die "--key-fingerprint requires a value"
            KEY_FINGERPRINT="$2"
            shift 2
            ;;
        --base-uri)
            [[ $# -ge 2 ]] || die "--base-uri requires a value"
            BASE_URI="$2"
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

[[ -n "$PACKAGES_DIR" ]] || die "--packages-dir is required"
[[ -n "$OUTPUT_DIR" ]] || die "--output-dir is required"
[[ -n "$KEY_FINGERPRINT" ]] || die "--key-fingerprint is required"
[[ -d "$PACKAGES_DIR" ]] || die "packages directory not found: $PACKAGES_DIR"

PACKAGES_DIR="$(cd -- "$PACKAGES_DIR" && pwd -P)"
mkdir -p -- "$OUTPUT_DIR"
OUTPUT_DIR="$(cd -- "$OUTPUT_DIR" && pwd -P)"
[[ "$OUTPUT_DIR" != "/" ]] || die "refusing to use / as --output-dir"

command -v gpg >/dev/null 2>&1 || die "gpg is required (install gnupg)"
command -v gzip >/dev/null 2>&1 || die "gzip is required"
command -v sha256sum >/dev/null 2>&1 || die "sha256sum is required"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/rustpad-apt.XXXXXX")"
trap 'rm -rf -- "$WORK"' EXIT
REPO="$WORK/repo"
mkdir -p -- "$REPO/pool" "$WORK/index"

# --- Validate the signing key -------------------------------------------------
FPR_UPPER="$(printf '%s' "$KEY_FINGERPRINT" | tr '[:lower:]' '[:upper:]' | tr -d '[:space:]')"
[[ "$FPR_UPPER" =~ ^[0-9A-F]{16,64}$ ]] || die "invalid OpenPGP key fingerprint: $KEY_FINGERPRINT"

if ! gpg --batch --with-colons --list-secret-keys "$FPR_UPPER" > "$WORK/keys.txt" 2> "$WORK/keys.err"; then
    cat "$WORK/keys.err" >&2 || true
    die "secret signing key $FPR_UPPER was not found in GNUPGHOME"
fi
if ! awk -F: -v wanted="$FPR_UPPER" '
    toupper($1) == "FPR" && toupper($10) == wanted { found = 1 }
    END { exit found ? 0 : 1 }
' "$WORK/keys.txt"; then
    die "signing key $FPR_UPPER is not an exact match for a secret key in GNUPGHOME"
fi

# --- Stage only safe .deb inputs ---------------------------------------------
shopt -s nullglob
debs=("$PACKAGES_DIR"/*.deb)
((${#debs[@]} > 0)) || die "no .deb packages found in $PACKAGES_DIR"

PACKAGE_NAMES=()
for source_deb in "${debs[@]}"; do
    [[ -f "$source_deb" ]] || die "package input is not a regular file: $source_deb"
    deb_name="$(basename -- "$source_deb")"
    [[ "$deb_name" =~ ^[A-Za-z0-9][A-Za-z0-9+.-]+_[A-Za-z0-9.+:~-]+_(amd64|all)\.deb$ ]] \
        || die "refusing unexpected package filename: $deb_name"
    if command -v dpkg-deb >/dev/null 2>&1; then
        pkg_name="$(dpkg-deb -f "$source_deb" Package)"
        pkg_version="$(dpkg-deb -f "$source_deb" Version)"
        pkg_arch="$(dpkg-deb -f "$source_deb" Architecture)"
        [[ -n "$pkg_name" && -n "$pkg_version" && -n "$pkg_arch" ]] \
            || die "invalid Debian control metadata in $deb_name"
        case "$deb_name" in
            "${pkg_name}_${pkg_version}_${pkg_arch}.deb") ;;
            *) die "filename $deb_name does not match control metadata ${pkg_name}_${pkg_version}_${pkg_arch}.deb" ;;
        esac
    fi
    cp -- "$source_deb" "$REPO/pool/$deb_name"
    PACKAGE_NAMES+=("$deb_name")
done
shopt -u nullglob

# Sort package names deterministically for metadata output.
if ((${#PACKAGE_NAMES[@]} > 1)); then
    mapfile -t PACKAGE_NAMES < <(printf '%s\n' "${PACKAGE_NAMES[@]}" | sort)
fi

# --- Generate Packages (prefer Ubuntu apt-ftparchive) -------------------------
if command -v apt-ftparchive >/dev/null 2>&1; then
    (cd -- "$REPO" && apt-ftparchive packages pool) > "$WORK/Packages"
elif command -v dpkg-deb >/dev/null 2>&1; then
    : > "$WORK/Packages"
    for deb in "$REPO"/pool/*.deb; do
        [[ -f "$deb" ]] || continue
        rel_path="${deb#"$REPO"/}"
        size="$(stat -c '%s' "$deb")"
        md5="$(md5sum -- "$deb" | awk '{print $1}')"
        sha1="$(sha1sum -- "$deb" | awk '{print $1}')"
        sha256="$(sha256sum -- "$deb" | awk '{print $1}')"
        sha512="$(sha512sum -- "$deb" | awk '{print $1}')"
        {
            dpkg-deb -f "$deb"
            echo "Filename: $rel_path"
            echo "Size: $size"
            echo "MD5sum: $md5"
            echo "SHA1: $sha1"
            echo "SHA256: $sha256"
            echo "SHA512: $sha512"
            echo
        } >> "$WORK/Packages"
    done
else
    die "apt-ftparchive or dpkg-deb is required to index packages"
fi

[[ -s "$WORK/Packages" ]] || die "generated Packages index is empty"
grep -q '^Filename: ' "$WORK/Packages" || die "Packages index has no Filename fields"
if grep -Eq '^Filename: (/|https?://)' "$WORK/Packages"; then
    die "Packages index contains an absolute or remote Filename; refusing to publish"
fi
# Keep every package path relative to the flat repository root, independent of
# whether apt-ftparchive emitted ./pool/... or a bare filename.
awk '
    /^Filename: / {
        path = $2
        sub(/^\.\//, "", path)
        if (path !~ /^pool\//) {
            path = "pool/" path
        }
        print "Filename: " path
        next
    }
    { print }
' "$WORK/Packages" > "$WORK/Packages.normalized"
mv -- "$WORK/Packages.normalized" "$WORK/Packages"
if grep -Eq '^Filename: (/|https?://)' "$WORK/Packages"; then
    die "normalised Packages index contains a non-relative Filename"
fi
gzip -9n -c "$WORK/Packages" > "$WORK/Packages.gz"
cp -- "$WORK/Packages" "$WORK/Packages.gz" "$WORK/index/"
cp -- "$WORK/Packages" "$WORK/Packages.gz" "$REPO/"

# --- Generate Release ---------------------------------------------------------
RELEASE_EPOCH="${SOURCE_DATE_EPOCH:-$(date -u +%s)}"
case "$RELEASE_EPOCH" in
    ''|*[!0-9]*) die "SOURCE_DATE_EPOCH must be a non-negative integer" ;;
esac
RELEASE_DATE="$(date -u -d "@$RELEASE_EPOCH" '+%a, %d %b %Y %H:%M:%S UTC')"

if command -v apt-ftparchive >/dev/null 2>&1; then
    (
        cd -- "$WORK/index"
        apt-ftparchive \
            -o APT::FTPArchive::Release::Origin=RustPad \
            -o APT::FTPArchive::Release::Label=RustPad \
            -o APT::FTPArchive::Release::Suite=./ \
            -o APT::FTPArchive::Release::Codename=./ \
            -o APT::FTPArchive::Release::Architectures=amd64 \
            -o APT::FTPArchive::Release::Components= \
            -o "APT::FTPArchive::Release::Description=RustPad Ubuntu APT repository" \
            release . > "$WORK/Release"
    )
    awk -v date="$RELEASE_DATE" '
        BEGIN { wrote = 0 }
        /^Date:/ { print "Date: " date; wrote = 1; next }
        { print }
        END { if (!wrote) print "Date: " date }
    ' "$WORK/Release" > "$WORK/Release.fixed"
    mv -- "$WORK/Release.fixed" "$WORK/Release"
else
    {
        echo "Origin: RustPad"
        echo "Label: RustPad"
        echo "Suite: ./"
        echo "Codename: ./"
        echo "Architectures: amd64"
        echo "Components:"
        echo "Date: $RELEASE_DATE"
        echo "Description: RustPad Ubuntu APT repository"
        for spec in "MD5Sum:md5sum" "SHA1:sha1sum" "SHA256:sha256sum" "SHA512:sha512sum"; do
            label="${spec%%:*}"
            tool="${spec#*:}"
            echo "$label:"
            for index_file in Packages Packages.gz; do
                size="$(stat -c '%s' "$WORK/index/$index_file")"
                hash="$("$tool" "$WORK/index/$index_file" | awk '{print $1}')"
                printf ' %s %s %s\n' "$hash" "$size" "$index_file"
            done
        done
    } > "$WORK/Release"
fi
cp -- "$WORK/Release" "$REPO/Release"

# --- Sign Release and export only the public key ------------------------------
sign_gpg() {
    if [[ -n "${RUSTPAD_APT_PASSPHRASE:-}" ]]; then
        gpg --batch --yes --pinentry-mode loopback --passphrase-fd 3 \
            --digest-algo SHA256 --local-user "$FPR_UPPER" "$@" \
            3<<<"$RUSTPAD_APT_PASSPHRASE"
    else
        gpg --batch --yes --digest-algo SHA256 --local-user "$FPR_UPPER" "$@"
    fi
}

sign_gpg --clearsign --output "$REPO/InRelease" "$REPO/Release"
sign_gpg --armor --detach-sign --output "$REPO/Release.gpg" "$REPO/Release"

gpg --batch --yes --export --output "$REPO/rustpad-archive-keyring.gpg" "$FPR_UPPER"
gpg --batch --yes --armor --export --output "$REPO/rustpad-archive-keyring.asc" "$FPR_UPPER"
[[ -s "$REPO/rustpad-archive-keyring.gpg" ]] || die "failed to export public signing key"
[[ -s "$REPO/rustpad-archive-keyring.asc" ]] || die "failed to export ASCII public signing key"

if command -v gpgv >/dev/null 2>&1; then
    gpgv --keyring "$REPO/rustpad-archive-keyring.gpg" "$REPO/InRelease" >/dev/null 2>&1 \
        || die "InRelease self-verification with the exported public key failed"
fi
if grep -R -q -- '-----BEGIN PGP PRIVATE KEY' "$REPO"; then
    die "private key material was found in generated repository output"
fi

# --- Write scoped Ubuntu source configuration --------------------------------
if [[ -z "$BASE_URI" ]]; then
    BASE_URI="file:$OUTPUT_DIR"
fi
BASE_URI="${BASE_URI// /%20}"
[[ "$BASE_URI" == */ ]] || BASE_URI="${BASE_URI}/"

cat > "$REPO/rustpad.sources" <<EOF
Types: deb
URIs: $BASE_URI
Suites: ./
Signed-By: /etc/apt/keyrings/rustpad-archive-keyring.gpg
EOF

cat > "$REPO/rustpad.list" <<EOF
deb [signed-by=/etc/apt/keyrings/rustpad-archive-keyring.gpg] $BASE_URI ./
EOF

PACKAGE_FILES_CSV="$(IFS=,; echo "${PACKAGE_NAMES[*]}")"
cat > "$REPO/repository.meta" <<EOF
package=rustpad
suite=./
component=flat
architecture=amd64
base_uri=$BASE_URI
output_dir=$OUTPUT_DIR
packages=$PACKAGE_FILES_CSV
inrelease=$OUTPUT_DIR/InRelease
packages_index=$OUTPUT_DIR/Packages
pool=$OUTPUT_DIR/pool
keyring=$OUTPUT_DIR/rustpad-archive-keyring.gpg
sources=$OUTPUT_DIR/rustpad.sources
EOF

# Normalise repository file modes for HTTP and local file: serving.
find "$REPO" -type d -exec chmod 0755 {} +
find "$REPO" -type f -exec chmod 0644 {} +

# Publish only after every index, signature and check succeeded.  The previous
# output remains untouched if anything above fails.
for entry in \
    pool Packages Packages.gz Release Release.gpg InRelease \
    rustpad-archive-keyring.gpg rustpad-archive-keyring.asc \
    rustpad.sources rustpad.list repository.meta; do
    rm -rf -- "$OUTPUT_DIR/$entry"
done
cp -a -- "$REPO/." "$OUTPUT_DIR/"

cat <<EOF
Published RustPad APT repository
  package: rustpad
  suite: ./
  component: flat
  output: $OUTPUT_DIR
  package files: $PACKAGE_FILES_CSV
  key fingerprint: $FPR_UPPER
EOF
