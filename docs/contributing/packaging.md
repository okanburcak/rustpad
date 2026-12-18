# Packaging and signed APT publishing

RustPad v1.0 builds a repeatable Ubuntu `.deb`, publishes a signed APT
repository and preserves user data. The packaging scripts are:

- `scripts/package-deb/build.sh`
- `scripts/package-deb/publish-apt.sh`

They are exercised by `packaging/deb/tests.rs` (registered from
`crates/app/tests/t100_package.rs`) and the release matrix in
`tests/release_matrix/mod.rs` (registered from
`crates/app/tests/t102_regression_matrix.rs`).

## Build a verified package

Build and verify the release binary first:

```bash
cargo build --locked --release --bin rustpad
```

Then package the supplied executable byte for byte:

```bash
scripts/package-deb/build.sh --binary target/release/rustpad --version 1.0.0 --output-dir dist
```

Expected output is `dist/rustpad_1.0.0_amd64.deb` (general form
`rustpad_VERSION_amd64.deb`). The package name is `rustpad`, the desktop
launcher is installed as `io.github.rustpad.RustPad.desktop` with the scalable
`io.github.rustpad.RustPad.svg` icon, runtime dependencies include GTK 4 and
GtkSourceView 5, and the binary embedded in the package is the supplied
`--binary` file byte for byte. The build identity/version is recorded in package
metadata.

## Sign two staged APT indices locally

Local mode builds a flat repository with relative package `Filename` paths and
an `InRelease` that APT verifies with a scoped `Signed-By` key. Use a
disposable `GNUPGHOME` and staging key with dummy release inputs:

```bash
export GNUPGHOME="$(mktemp -d)"
chmod 700 "$GNUPGHOME"
gpg --batch --pinentry-mode loopback --passphrase '' --quick-gen-key \
  "RustPad Staging <staging@example.invalid>" rsa3072 sign 1d
FINGERPRINT="$(gpg --batch --with-colons --list-secret-keys | awk -F: '/^fpr:/ {print $10; exit}')"
scripts/package-deb/publish-apt.sh --packages-dir dist --output-dir apt-repo --key-fingerprint "$FINGERPRINT"
```

The publisher creates a flat repository containing the package pool, relative
package metadata, `Packages`, `Release` and signed `InRelease` verified with the
fingerprint's public key. Record the publisher-reported **repository suite,
component, package name (`rustpad`) and output paths** in the release evidence
when the conductor runs the staging check on the actual packages. Test the
repository only with trusted keys and a scoped `.sources` file; run the staged
checks including rejection of an untrusted key every time.

## Staged verification matrix

Run packaging, install, upgrade and removal checks as root in a disposable
Ubuntu container with its default capabilities (so APT can drop privileges for
downloads) and run the installed editor as an unprivileged user on a virtual
display. The staged checks cover:

1. Signed `InRelease` verification with the scoped `Signed-By` key over
   `file:` with networking disabled; the untrusted key must be rejected.
2. Install from the repository, then upgrade to a newer staged version through
   APT.
3. Launch through Gio using the installed desktop entry
   (`gio launch`/`gtk-launch io.github.rustpad.RustPad`) and launch from a
   terminal with two files whose paths contain spaces and Turkish text.
4. Draft recovery after upgrade: a dirty draft recorded before upgrade is
   offered and restored after the new package is installed.
5. Removal and purge: package files are removed while user files under the
   user's `~/.config/rustpad` and `~/.local/state/rustpad` (drafts, preferences)
   remain intact.

The earlier Ubuntu preflight validated signed `InRelease`, scoped `Signed-By`,
install/upgrade/purge over `file:` and the v0.5.1 desktop/menu/multifile/draft/
purge workflow. The same matrix must run on the actual v1.0 packages.

## Public publishing workflow and deployment setup

Public publishing remains **disabled until the repository opts in** to signed
publication. When enabled, the publishing workflow:

- triggers from an approved GitHub Release and publishes **only approved
  GitHub Release assets** (verified `.deb` packages, never arbitrary artifacts);
- signs metadata with the authorized repository signing key;
- uses the same packaging and signing procedure as local `build.sh` and
  `publish-apt.sh` so `Filename` entries stay relative and `InRelease` is
  verifiable with a scoped `Signed-By=`;
- keeps the private signing key out of the source tree, build artifacts and
  workflow logs. Store it only in the repository/CI secret mechanism and,
  preferably, sign through a protected environment; never echo or persist key
  material in build output.

Deployment steps requiring repository setup (document these in the release
evidence when they change):

1. Create the protected signing environment/secret holding the authorized
   repository private key and its key id/fingerprint; configure branch/tag and
   environment approval rules so untrusted branches cannot sign.
2. Configure the static hosting target for the signed repository (for example
   GitHub Pages) and the release approval/gating rule for which GitHub Release
   assets may be ingested.
3. Publish the public key at a stable URL and provide a `rustpad.sources` file
   scoped with `Signed-By=` pointing at the keyring and repository root.
4. Keep the public publishing job disabled (`workflow_dispatch`/opt-in guard or
   equivalent) until those repository settings and the authorized key are in
   place, then run the staged checks including untrusted-key rejection before
   enabling public publication.

No private key belongs in the checkout, in `dist/`, in `apt-repo/` or in
workflow logs. The local staging key above is disposable and only for tests.

## User data preservation

Package scripts must not remove or overwrite user data. Preferences live in
`$XDG_CONFIG_HOME/rustpad` / `~/.config/rustpad`; session state, drafts, recent
files and replace backups live in `$XDG_STATE_HOME/rustpad` /
`~/.local/state/rustpad`. `apt remove` and `apt purge` remove program, desktop
and icon files only; recovery drafts and preferences must survive removal and
reappear after reinstall.
