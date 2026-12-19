#!/usr/bin/env bash
#
# Staged, network-free checks for the RustPad DEB builder and APT publisher.
#
# This is the same procedure used by .github/workflows/publish-apt.yml before
# any repository signing key is touched.  It creates disposable staging keys
# and dummy release inputs, builds two signed flat APT indices, verifies them
# with APT using a scoped Signed-By key, and verifies that an untrusted key is
# rejected by both gpgv and APT.  It needs no network and writes only to a
# temporary directory.
set -euo pipefail
umask 022
export LC_ALL=C
export TZ=UTC

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"

die() {
    echo "staged-check.sh: error: $*" >&2
    exit 1
}

for tool in bash dpkg-deb gpg gpgv sha256sum apt-get apt-cache; do
    command -v "$tool" >/dev/null 2>&1 || die "required tool not found: $tool"
done

WORK="$(mktemp -d "${TMPDIR:-/tmp}/rustpad-staged-check.XXXXXX")"
trap 'rm -rf -- "$WORK"' EXIT
chmod 0755 "$WORK"

generate_key() {
    local home="$1"
    local identity="$2"
    mkdir -p -- "$home"
    chmod 0700 "$home"
    GNUPGHOME="$home" gpg --batch --yes --no-tty --pinentry-mode loopback \
        --passphrase '' --quick-generate-key "$identity" rsa2048 sign 1d \
        >/dev/null 2>&1
    local listing
    listing="$(GNUPGHOME="$home" gpg --batch --with-colons --list-secret-keys)"
    awk -F: '$1 == "fpr" { print $10; exit }' <<<"$listing"
}

TRUSTED_HOME="$WORK/gnupg-trusted"
UNTRUSTED_HOME="$WORK/gnupg-untrusted"
TRUSTED_FPR="$(generate_key "$TRUSTED_HOME" "RustPad Staging <staging@rustpad.invalid>")"
UNTRUSTED_FPR="$(generate_key "$UNTRUSTED_HOME" "Untrusted Staging <untrusted@rustpad.invalid>")"
[[ -n "$TRUSTED_FPR" ]] || die "failed to generate trusted staging key"
[[ -n "$UNTRUSTED_FPR" ]] || die "failed to generate untrusted staging key"
[[ "$TRUSTED_FPR" != "$UNTRUSTED_FPR" ]] || die "staging keys must be distinct"

printf '#!/bin/sh\necho staged-rustpad\n' > "$WORK/rustpad-fixture"
cp -- "$WORK/rustpad-fixture" "$WORK/rustpad-fixture-v2"
printf '# second staged build\n' >> "$WORK/rustpad-fixture-v2"

bash "$SCRIPT_DIR/build.sh" \
    --binary "$WORK/rustpad-fixture" --version 0.5.1 \
    --output-dir "$WORK/packages-v1" >/dev/null
bash "$SCRIPT_DIR/build.sh" \
    --binary "$WORK/rustpad-fixture-v2" --version 0.5.2 \
    --output-dir "$WORK/packages-v2" >/dev/null

REPO="$WORK/repo"
mkdir -p -- "$REPO"
chmod 0755 "$REPO"

publish_repo() {
    local packages_dir="$1"
    local expected_deb="$2"
    local expected_version="$3"
    GNUPGHOME="$TRUSTED_HOME" bash "$SCRIPT_DIR/publish-apt.sh" \
        --packages-dir "$packages_dir" \
        --output-dir "$REPO" \
        --key-fingerprint "$TRUSTED_FPR" \
        --base-uri "file:$REPO" >/dev/null

    local file
    for file in Packages Packages.gz Release Release.gpg InRelease \
        rustpad-archive-keyring.gpg rustpad-archive-keyring.asc \
        rustpad.sources rustpad.list repository.meta; do
        [[ -s "$REPO/$file" ]] || die "missing repository output: $file"
    done
    [[ -f "$REPO/pool/$expected_deb" ]] || die "missing package in pool: $expected_deb"
    grep -q "^Filename: pool/$expected_deb\$" "$REPO/Packages" \
        || die "Packages does not contain relative Filename for $expected_deb"
    grep -q "^Version: $expected_version\$" "$REPO/Packages" \
        || die "Packages does not contain version $expected_version"
    if grep -Eq '^Filename: (/|https?://)' "$REPO/Packages"; then
        die "Packages contains non-relative Filename"
    fi
    grep -q '^Signed-By: /etc/apt/keyrings/rustpad-archive-keyring.gpg$' "$REPO/rustpad.sources" \
        || die "rustpad.sources is not scoped with Signed-By"
    grep -q '^Suites: ./$' "$REPO/rustpad.sources" \
        || die "rustpad.sources does not use the flat suite"
    gpgv --keyring "$REPO/rustpad-archive-keyring.gpg" "$REPO/InRelease" >/dev/null 2>&1 \
        || die "exported key does not verify $REPO/InRelease"

    local extract="$WORK/extract-$expected_version"
    mkdir -p -- "$extract"
    dpkg-deb -x "$REPO/pool/$expected_deb" "$extract"
    local fixture="$WORK/rustpad-fixture"
    if [[ "$expected_version" == "0.5.2" ]]; then
        fixture="$WORK/rustpad-fixture-v2"
    fi
    cmp -s -- "$fixture" "$extract/usr/bin/rustpad" \
        || die "packaged executable differs from the supplied binary"
}

apt_update_repo() {
    local keyring="$1"
    local root="$2"
    local repo="$3"
    mkdir -p -- "$root/etc/sources.list.d" "$root/etc/trusted.gpg.d" \
        "$root/state/lists/partial" "$root/cache/archives/partial" "$root/log"
    cat > "$root/etc/sources.list.d/rustpad.sources" <<EOF
Types: deb
URIs: file:$repo
Suites: ./
Components:
Signed-By: $keyring
EOF
    chmod -R a+rX "$root/etc"
    chmod 0777 "$root/state" "$root/state/lists" "$root/state/lists/partial" \
        "$root/cache" "$root/cache/archives" "$root/cache/archives/partial" "$root/log"
    local user_args=()
    if [[ "$(id -u)" -ne 0 ]]; then
        user_args=(-o "APT::Sandbox::User=$(id -un)")
    fi
    local status=/var/lib/dpkg/status
    [[ -r "$status" ]] || status=/dev/null
    apt-get \
        -o "Dir::Etc::sourcelist=/dev/null" \
        -o "Dir::Etc::sourceparts=$root/etc/sources.list.d/" \
        -o "Dir::Etc::trusted=/dev/null" \
        -o "Dir::Etc::trustedparts=$root/etc/trusted.gpg.d/" \
        -o "Dir::State=$root/state" \
        -o "Dir::State::status=$status" \
        -o "Dir::Cache=$root/cache" \
        -o "Dir::Log=$root/log" \
        -o "Debug::NoLocking=1" \
        -o "APT::Get::List-Cleanup=0" \
        -o "Acquire::AllowInsecureRepositories=false" \
        -o "Acquire::AllowDowngradeToInsecureRepositories=false" \
        "${user_args[@]}" update
}

apt_candidate() {
    local root="$1"
    local status=/var/lib/dpkg/status
    [[ -r "$status" ]] || status=/dev/null
    # Read the entire policy output so apt-cache can finish under pipefail.
    apt-cache \
        -o "Dir::Etc::sourcelist=/dev/null" \
        -o "Dir::Etc::sourceparts=$root/etc/sources.list.d/" \
        -o "Dir::Etc::trusted=/dev/null" \
        -o "Dir::Etc::trustedparts=$root/etc/trusted.gpg.d/" \
        -o "Dir::State=$root/state" \
        -o "Dir::State::status=$status" \
        -o "Dir::Cache=$root/cache" \
        -o "Dir::Log=$root/log" \
        policy rustpad | awk '/^[[:space:]]*Candidate:/ && !printed { print $2; printed = 1 }'
}

# 1. First staged index (v0.5.1).
publish_repo "$WORK/packages-v1" "rustpad_0.5.1_amd64.deb" "0.5.1"
cp -- "$REPO/InRelease" "$WORK/InRelease-v1"

APT_OK="$WORK/apt-ok"
apt_update_repo "$REPO/rustpad-archive-keyring.gpg" "$APT_OK" "$REPO" >/dev/null
candidate="$(apt_candidate "$APT_OK")"
[[ "$candidate" == "0.5.1" ]] || die "expected APT candidate 0.5.1, got: $candidate"

# 2. Second staged index (v0.5.2), published over the first repository.
publish_repo "$WORK/packages-v2" "rustpad_0.5.2_amd64.deb" "0.5.2"
if cmp -s -- "$WORK/InRelease-v1" "$REPO/InRelease"; then
    die "second staged release did not replace the signed index"
fi

apt_update_repo "$REPO/rustpad-archive-keyring.gpg" "$APT_OK" "$REPO" >/dev/null
candidate="$(apt_candidate "$APT_OK")"
[[ "$candidate" == "0.5.2" ]] || die "expected APT upgrade candidate 0.5.2, got: $candidate"

# 3. Reject the same signed metadata with an unrelated key.
GNUPGHOME="$UNTRUSTED_HOME" gpg --batch --yes --export \
    --output "$WORK/wrong-keyring.gpg" "$UNTRUSTED_FPR"
if gpgv --keyring "$WORK/wrong-keyring.gpg" "$REPO/InRelease" >/dev/null 2>&1; then
    die "untrusted key unexpectedly verified InRelease"
fi
APT_BAD="$WORK/apt-untrusted"
if apt_update_repo "$WORK/wrong-keyring.gpg" "$APT_BAD" "$REPO" > "$WORK/apt-untrusted.out" 2>&1; then
    die "APT accepted signed metadata for an untrusted key"
fi
if ! grep -Eqi 'NO_PUBKEY|not signed|couldn.t be verified|signature' "$WORK/apt-untrusted.out"; then
    cat "$WORK/apt-untrusted.out" >&2
    die "APT rejected untrusted key for an unexpected reason"
fi

if grep -R -q -- '-----BEGIN PGP PRIVATE KEY' "$REPO"; then
    die "private key material leaked into repository output"
fi

echo "staged-check: ok (suite ./, component flat, package rustpad, signed v0.5.1 -> v0.5.2, untrusted key rejected)"
