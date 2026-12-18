# RustPad Ubuntu package and signed APT repository

This directory contains the packaging inputs for the RustPad `.deb` and the
local/publisher helper scripts. The scripts are non-interactive and safe to run
from CI or a disposable Ubuntu container.

## Supported targets and package metadata

- **Distribution target:** Ubuntu 24.04 LTS (noble) amd64 and later Ubuntu
  releases that provide GTK 4.8+ and GtkSourceView 5.6+.
- **Architecture:** `amd64`.
- **Package name:** `rustpad`.
- **Runtime dependencies:** `libc6`, `libgtk-4-1 (>= 4.8)`,
  `libgtksourceview-5-0 (>= 5.6)`.
- **Installed paths:**
  - `/usr/bin/rustpad` — supplied executable embedded byte for byte
  - `/usr/share/applications/io.github.rustpad.RustPad.desktop` — desktop
    launcher (`Exec=rustpad %F`, registers text/JSON/XML MIME types)
  - `/usr/share/icons/hicolor/scalable/apps/io.github.rustpad.RustPad.svg`
  - `/usr/share/doc/rustpad/{copyright,changelog.Debian.gz,build-info}`
- **Build identity:** control fields `X-RustPad-Target`,
  `X-RustPad-Binary-SHA256` and `/usr/share/doc/rustpad/build-info` identify the
  exact package version, target and executable SHA-256. Identical inputs produce
  byte-identical `.deb` archives (`SOURCE_DATE_EPOCH` defaults to `1704067200`;
  ownership, modes, timestamps and `gzip -n` output are normalised).

## Package a verified binary

```bash
scripts/package-deb/build.sh \
  --binary target/release/rustpad \
  --version 1.0.0 \
  --output-dir dist/deb
```

The command prints the output path and creates:

```text
dist/deb/rustpad_1.0.0_amd64.deb
```

The supplied executable is checked as a non-empty regular file and copied to
`/usr/bin/rustpad` without stripping or transforming it.

## Staged checks (no repository key needed)

```bash
scripts/package-deb/staged-check.sh
```

This uses disposable staging keys and dummy release inputs in a temporary
directory. It builds two packages (`0.5.1` and `0.5.2`), signs two flat APT
indices with the same publisher procedure, verifies relative package paths and
the scoped `Signed-By` source file, runs `apt-get update` plus `apt-cache
policy` through both releases (`0.5.1` -> `0.5.2`), and verifies that both
`gpgv` and APT reject the repository when `Signed-By` names an unrelated
untrusted key.

## Sign a flat APT repository locally

The publisher accepts a directory of `.deb` files and an existing `GNUPGHOME`
containing the private signing key identified by `--key-fingerprint`:

```bash
scripts/package-deb/publish-apt.sh \
  --packages-dir dist/deb \
  --output-dir dist/apt \
  --key-fingerprint "$RUSTPAD_APT_KEY_FINGERPRINT"
```

An optional `--base-uri URI` controls the URI written to `rustpad.sources` and
`rustpad.list`; without it local mode writes a `file:OUTPUT_DIR` URI. For a
protected key, pass `RUSTPAD_APT_PASSPHRASE` through the environment (the script
feeds it on a file descriptor, not on the command line).

The resulting flat repository is recorded in `repository.meta`:

- **Suite:** `./` (flat repository)
- **Component:** `flat` (empty in the `.sources` stanza, as required for a
  flat repository)
- **Package name:** `rustpad`
- **Architecture:** `amd64`
- **Output paths:** package copies in `pool/`; indices `Packages` and
  `Packages.gz`; signed metadata `Release`, `Release.gpg` and `InRelease`;
  public key `rustpad-archive-keyring.gpg` and
  `rustpad-archive-keyring.asc`; Ubuntu source files `rustpad.sources` and
  `rustpad.list`; metadata `repository.meta`.

`Packages` entries always use relative paths such as
`Filename: pool/rustpad_1.0.0_amd64.deb`. Output is staged in a temporary
directory and only replaces the repository after indexes, signatures, public
key export and self-verification succeed; a bad fingerprint or signing failure
leaves a previously published repository untouched. Only public key material
is copied out of `GNUPGHOME`.

### Conductor non-interactive commands

Package a verified binary and sign staged indices with a disposable staging
key (the same steps as `staged-check.sh`):

```bash
# 1. Package the verified binary for the first and second staged release
scripts/package-deb/build.sh \
  --binary target/release/rustpad \
  --version 1.0.0 \
  --output-dir /tmp/rustpad-deb-v1
scripts/package-deb/build.sh \
  --binary target/release/rustpad \
  --version 1.0.1 \
  --output-dir /tmp/rustpad-deb-v2

# 2. Prepare a disposable staging key (or point GNUPGHOME at an existing one)
export GNUPGHOME=/tmp/rustpad-staging-gnupg
mkdir -m 700 -p "$GNUPGHOME"
gpg --batch --passphrase '' --quick-generate-key \
  "RustPad Staging <staging@rustpad.invalid>" rsa2048 sign 1d
FPR=$(gpg --batch --with-colons --list-secret-keys \
  | awk -F: '$1 == "fpr" { print $10; exit }')

# 3. Sign index 1 then index 2
scripts/package-deb/publish-apt.sh \
  --packages-dir /tmp/rustpad-deb-v1 \
  --output-dir /tmp/rustpad-apt-v1 \
  --key-fingerprint "$FPR"
scripts/package-deb/publish-apt.sh \
  --packages-dir /tmp/rustpad-deb-v2 \
  --output-dir /tmp/rustpad-apt-v2 \
  --key-fingerprint "$FPR"

# 4. Always run the staged trusted/untrusted checks
scripts/package-deb/staged-check.sh
```

Each publish prints and writes `repository.meta` with suite `./`, component
`flat`, package `rustpad`, and the output paths `InRelease`, `Packages`, `pool`
and `rustpad-archive-keyring.gpg`.

## Install, launch, upgrade and clean uninstall on Ubuntu

Install the public key and scoped source file, then run APT:

```bash
sudo install -Dm644 rustpad-archive-keyring.gpg \
  /etc/apt/keyrings/rustpad-archive-keyring.gpg
sudo install -Dm644 rustpad.sources \
  /etc/apt/sources.list.d/rustpad.sources
sudo apt-get update
sudo apt-get install rustpad
```

`rustpad.sources` contains:

```text
Types: deb
URIs: <repository URI>
Suites: ./
Components:
Signed-By: /etc/apt/keyrings/rustpad-archive-keyring.gpg
```

Launch RustPad from the Ubuntu application menu (the desktop launcher runs
`rustpad %F`) or from a terminal with one or more files, including paths with
spaces and non-ASCII names:

```bash
rustpad "İstanbul notes.txt" path/to/other-file.json
```

Publishing a newer `.deb` to the same repository index and running
`sudo apt-get update && sudo apt-get upgrade` upgrades the installed package.

Removal is clean and preserves user data:

```bash
sudo apt-get remove rustpad    # or: sudo apt-get purge rustpad
```

The package installs no maintainer scripts and no files under `/home`,
`$XDG_STATE_HOME`, `$XDG_CONFIG_HOME` or `$XDG_CACHE_HOME`. Removing or purging
the package therefore never deletes user drafts, sessions, preferences or
other files in `~/.local/state/rustpad`, `~/.config/rustpad` or user-selected
document paths.

## Public GitHub Actions publishing

The workflow is `.github/workflows/publish-apt.yml`. It triggers on
`release: published` (and manual `workflow_dispatch` with an existing tag).
Publishing is **disabled by default**: the publish job runs only when the
repository variable `RUSTPAD_APT_PUBLISH_ENABLED` is exactly `true`. The staged
checks job always runs, including untrusted-key rejection, without any
repository signing secret.

### Tool evaluation and chosen publisher

The evaluation recorded in `docs/development-apt.md` compared:

- `apt-repo-builder` v1.0.0: its generated `Filename` was the absolute GitHub
  release URL; Ubuntu APT appended it to the repository URL and got HTTP 404.
- Plow: archived upstream, useful only as a reference.
- deb-github: redirects downloads to GitHub, but its documented setup skips APT
  signature verification and requires Cloudflare Pages plus a separate signing
  step.

The chosen publisher is therefore Ubuntu's `apt-ftparchive` plus GnuPG in
`scripts/package-deb/publish-apt.sh`, deployed as a static GitHub Pages
artifact. Release `.deb` files are copied into the Pages `pool/`, indexed with
relative paths and signed into `InRelease`; GitHub Releases remain the source
for each approved package asset.

### Repository setup required before enabling publication

1. Generate or designate the RustPad repository signing key offline and keep
   the private key out of the repository.
2. In GitHub repository settings, add:
   - variable `RUSTPAD_APT_PUBLISH_ENABLED = true` (omit or set false to keep
     public publishing disabled);
   - variable `RUSTPAD_APT_KEY_FINGERPRINT` = authorized primary fingerprint;
   - secret `RUSTPAD_APT_SIGNING_KEY` = ASCII-armored private signing key;
   - optional secret `RUSTPAD_APT_PASSPHRASE` if the key is passphrase
     protected;
   - optional variable `RUSTPAD_APT_BASE_URI` (defaults to the Pages base URL).
3. Under **Settings > Pages**, set **Build and deployment > Source** to
   **GitHub Actions**.
4. Optionally create/protect the `apt-pages` environment to require approval
   before deployment.
5. Publish a GitHub Release whose tag matches the asset version, for example
   tag `v1.0.0` with asset `rustpad_1.0.0_amd64.deb`. Other `.deb` names are
   rejected; release assets are validated with `dpkg-deb -f` and checked
   against `SHA256SUMS` when that asset is present. The job rebuilds the Pages
   repository from published non-prerelease releases, so older approved
   versions remain available for pinned installs.

The private key is written only under `$RUNNER_TEMP` (mode 0700), imported with
GnuPG, removed by an `EXIT` trap, and checked against the Pages artifact and
repository tree before upload. The public keyring is exported into the Pages
artifact for download.

### Failure and retry behaviour

- `build.sh` stages in a temporary directory and moves the finished `.deb` into
  place only after `dpkg-deb` succeeds; a failed build leaves no partial package.
- `publish-apt.sh` stages and verifies the complete repository (including the
  exported-key `InRelease` check) before replacing managed output entries;
  rerunning after a failure safely retries from the existing repository.
- The workflow's staged checks fail closed on missing tools, invalid metadata,
  mismatched release asset names/digests, untrusted-key acceptance, or private
  key material in the artifact. GitHub Actions deployment is idempotent and
  uses a non-cancelling concurrency group, so a retried publish rebuilds the
  same static repository from the approved release assets.
