# Ubuntu packaging and APT

Create a reproducible package procedure with runtime dependencies, desktop entry, icon, launcher, version metadata, supported Ubuntu targets and a clean uninstall path.

### Step 4 · Automate APT publishing with GitHub Actions

Trigger the publisher after a GitHub Release with RustPad `.deb` assets is published. Use an existing repository tool to generate signed APT metadata and publish it to static hosting. Keep GitHub Releases as the source for package downloads where the chosen tool supports it. Provide an Ubuntu `.sources` file scoped to the RustPad public key through `Signed-By`. [Ubuntu APT source configuration](https://manpages.ubuntu.com/manpages/noble/man5/sources.list.5.html)

- **apt-repo-builder** is the first tool to evaluate. Its published documentation describes a stateless GitHub Releases aggregator with native `.deb` parsing and OpenPGP signing. The current upstream presents `deb-pm` as under test. Verify release ingestion, signing and direct downloads from GitHub on the version selected for the workflow. [Published package documentation](https://pkg.go.dev/github.com/etnz/apt-repo-builder) · [Upstream repository](https://github.com/etnz/apt-repo-builder)
- **Plow** provides a reusable workflow for GitHub Pages with repository signing and retention of a configurable number of versions. Its upstream repository is archived, so use it as a reference during evaluation. [Plow repository](https://github.com/frostyard/plow)
- **deb-github** builds APT indices from GitHub packages, serves them on Cloudflare Pages and redirects downloads to GitHub. Its documented setup skips APT signature verification. Evaluate it with a signing step that supports RustPad's `Signed-By` setup. [deb-github repository](https://github.com/iBug/deb-github)

#### Publisher evaluation on Ubuntu 24.04

- The archived `apt-repo-builder` v1.0.0 source uses the release download URL as `Filename`. With signed metadata served over loopback, Ubuntu APT appended that absolute URL to the repository URL and received HTTP 404. The tag is available through the Go module mirror, and the current `deb-pm` documentation describes downloading remote inputs into the repository pool. [Archived v1.0.0 source](https://proxy.golang.org/github.com/etnz/apt-repo-builder/@v/v1.0.0.zip) · [Current repository manifest](https://github.com/etnz/apt-repo-builder/blob/master/Documentation.md)
- Plow is archived. The `deb-github` redirect approach works with signed metadata when `Filename` stays relative and hosting provides an HTTP redirect. The same Ubuntu APT test verified the signed index, followed the redirect to a second loopback server and downloaded byte-identical package data. [Plow repository](https://github.com/frostyard/plow) · [deb-github deployment model](https://github.com/iBug/deb-github#how-it-works)
- For static GitHub Pages publishing, use Ubuntu's `apt-ftparchive` and GnuPG. Ingest the verified `.deb` from its GitHub Release, include it in the Pages package pool, generate a relative index and sign `InRelease`. This keeps the Release as the source for each published package and supports direct manual downloads from the Release. [Ubuntu apt-ftparchive manual](https://manpages.ubuntu.com/manpages/noble/man1/apt-ftparchive.1.html)

## Acceptance check

Build and install a candidate on a clean Ubuntu test machine. Launch from desktop and terminal, open multiple files and uninstall without deleting user data. Repeat on the final build in T103. On clean Ubuntu, verify signed metadata using the RustPad key, install with APT, publish a newer test release and upgrade through APT.
