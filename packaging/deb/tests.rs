//! Focused T100 packaged-DEB and signed-APT regression tests.
//!
//! These tests drive the real scripts in `scripts/package-deb/` with real
//! `dpkg-deb`, GnuPG, `gpgv` and (when present) APT, using disposable keys and
//! temporary directories.  They are registered through
//! `crates/app/tests/t100_package.rs` and need no display or network.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const TEST_EPOCH: &str = "1704067200";
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("rustpad-t100-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        // Keep temporary repositories traversable by APT's sandbox user.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Self { path }
    }

    fn join(&self, part: &str) -> PathBuf {
        self.path.join(part)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn repo_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        let manifest = dir.join("Cargo.toml");
        if fs::read_to_string(&manifest).is_ok_and(|text| text.contains("[workspace]")) {
            return dir;
        }
        assert!(dir.pop(), "workspace root not found");
    }
}

fn tool_present(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn run(program: &str, args: &[&str], env: &[(&str, &str)], cwd: Option<&Path>) -> Output {
    let mut command = Command::new(program);
    command.args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    command
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn {program}: {error}"))
}

fn assert_success(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn generate_gpg_key(home: &Path, identity: &str) -> String {
    fs::create_dir_all(home).unwrap();
    set_mode(home, 0o700);
    let generated = Command::new("gpg")
        .env("GNUPGHOME", home)
        .args([
            "--batch",
            "--yes",
            "--no-tty",
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-generate-key",
            identity,
            "rsa2048",
            "sign",
            "1d",
        ])
        .output()
        .expect("spawn gpg --quick-generate-key");
    assert_success(&generated, "gpg staging key generation");

    let listed = Command::new("gpg")
        .env("GNUPGHOME", home)
        .args(["--batch", "--with-colons", "--list-secret-keys"])
        .output()
        .expect("spawn gpg --list-secret-keys");
    assert_success(&listed, "gpg --list-secret-keys");
    let text = stdout_text(&listed);
    let fingerprint = text
        .lines()
        .find_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            (fields.first() == Some(&"fpr"))
                .then(|| fields.get(9).copied().unwrap_or_default())
                .filter(|value| !value.is_empty())
        })
        .expect("generated key has a fingerprint");
    fingerprint.to_string()
}

fn build_fixture_deb(
    root: &Path,
    tmp: &TempDir,
    label: &str,
    version: &str,
    payload: &[u8],
) -> PathBuf {
    let fixture = tmp.join(&format!("{label}-binary"));
    fs::write(&fixture, payload).unwrap();
    let output_dir = tmp.join(&format!("{label}-packages"));
    let built = run(
        "bash",
        &[
            "scripts/package-deb/build.sh",
            "--binary",
            fixture.to_str().unwrap(),
            "--version",
            version,
            "--output-dir",
            output_dir.to_str().unwrap(),
        ],
        &[("SOURCE_DATE_EPOCH", TEST_EPOCH)],
        Some(root),
    );
    assert_success(&built, "build.sh fixture package");
    output_dir.join(format!("rustpad_{version}_amd64.deb"))
}

fn publish_repo(
    root: &Path,
    gnupg_home: &Path,
    fingerprint: &str,
    packages_dir: &Path,
    output_dir: &Path,
) -> Output {
    let packages = packages_dir.to_str().unwrap();
    let output = output_dir.to_str().unwrap();
    let home = gnupg_home.to_str().unwrap();
    run(
        "bash",
        &[
            "scripts/package-deb/publish-apt.sh",
            "--packages-dir",
            packages,
            "--output-dir",
            output,
            "--key-fingerprint",
            fingerprint,
        ],
        &[("GNUPGHOME", home), ("SOURCE_DATE_EPOCH", TEST_EPOCH)],
        Some(root),
    )
}

fn apt_command(program: &str, root: &Path, repo: &Path, keyring: &Path) -> Command {
    let apt_root = root.join("apt");
    fs::create_dir_all(apt_root.join("etc/sources.list.d")).unwrap();
    fs::create_dir_all(apt_root.join("etc/trusted.gpg.d")).unwrap();
    fs::create_dir_all(apt_root.join("state/lists/partial")).unwrap();
    fs::create_dir_all(apt_root.join("cache/archives/partial")).unwrap();
    fs::create_dir_all(apt_root.join("log")).unwrap();
    let sources = apt_root.join("etc/sources.list.d/rustpad.sources");
    fs::write(
        &sources,
        format!(
            "Types: deb\nURIs: file:{}\nSuites: ./\nComponents:\nSigned-By: {}\n",
            repo.display(),
            keyring.display()
        ),
    )
    .unwrap();
    set_mode(&apt_root, 0o755);
    set_mode(&apt_root.join("etc"), 0o755);
    set_mode(&apt_root.join("etc/sources.list.d"), 0o755);
    set_mode(&apt_root.join("etc/trusted.gpg.d"), 0o755);
    set_mode(&sources, 0o644);
    for rel in [
        "state",
        "state/lists",
        "state/lists/partial",
        "cache",
        "cache/archives",
        "cache/archives/partial",
        "log",
    ] {
        set_mode(&apt_root.join(rel), 0o777);
    }

    let uid = stdout_text(&run("id", &["-u"], &[], None));
    let status = if Path::new("/var/lib/dpkg/status").is_file() {
        "/var/lib/dpkg/status"
    } else {
        "/dev/null"
    };
    // apt expects each -o option and its value as separate arguments.
    let raw_args = [
        "Dir::Etc::sourcelist=/dev/null".to_string(),
        format!(
            "Dir::Etc::sourceparts={}/",
            apt_root.join("etc/sources.list.d").display()
        ),
        "Dir::Etc::trusted=/dev/null".to_string(),
        format!(
            "Dir::Etc::trustedparts={}/",
            apt_root.join("etc/trusted.gpg.d").display()
        ),
        format!("Dir::State={}", apt_root.join("state").display()),
        format!("Dir::State::status={status}"),
        format!("Dir::Cache={}", apt_root.join("cache").display()),
        format!("Dir::Log={}", apt_root.join("log").display()),
        "Debug::NoLocking=1".to_string(),
    ];
    let mut command = Command::new(program);
    for value in &raw_args {
        command.arg("-o").arg(value);
    }
    if uid.trim() != "0" {
        let user = stdout_text(&run("id", &["-un"], &[], None));
        command
            .arg("-o")
            .arg(format!("APT::Sandbox::User={}", user.trim()));
    }
    command
        .arg("-o")
        .arg("APT::Get::List-Cleanup=0")
        .arg("-o")
        .arg("Acquire::AllowInsecureRepositories=false")
        .arg("-o")
        .arg("Acquire::AllowDowngradeToInsecureRepositories=false")
        .env("LC_ALL", "C");
    command
}

/// Regression for the packaged build: the supplied executable must be embedded
/// byte for byte, the package must carry the desktop launcher, icon, runtime
/// dependencies and Ubuntu/build identity, and identical inputs must produce
/// byte-identical `.deb` archives.
#[test]
fn t100_build_deb_embeds_binary_and_is_reproducible() {
    let root = repo_root();
    let tmp = TempDir::new("build");
    let fixture_bytes =
        b"#!/bin/sh\n# t100 packaged executable fixture\nprintf 'rustpad-t100\\n'\n";
    let fixture = tmp.join("rustpad-fixture");
    fs::write(&fixture, fixture_bytes).unwrap();

    let out_a = tmp.join("out-a");
    let out_b = tmp.join("out-b");
    for out in [&out_a, &out_b] {
        let built = run(
            "bash",
            &[
                "scripts/package-deb/build.sh",
                "--binary",
                fixture.to_str().unwrap(),
                "--version",
                "0.5.1",
                "--output-dir",
                out.to_str().unwrap(),
            ],
            &[],
            Some(&root),
        );
        assert_success(&built, "reproducible build.sh run");
        assert!(stdout_text(&built)
            .trim()
            .ends_with("rustpad_0.5.1_amd64.deb"));
    }

    let deb_a = out_a.join("rustpad_0.5.1_amd64.deb");
    let deb_b = out_b.join("rustpad_0.5.1_amd64.deb");
    assert!(deb_a.is_file());
    assert!(deb_b.is_file());
    assert_eq!(
        fs::read(&deb_a).unwrap(),
        fs::read(&deb_b).unwrap(),
        "identical package inputs must yield identical .deb bytes"
    );

    let extract = tmp.join("extract");
    let extracted = run(
        "dpkg-deb",
        &["-x", deb_a.to_str().unwrap(), extract.to_str().unwrap()],
        &[],
        None,
    );
    assert_success(&extracted, "dpkg-deb -x");
    assert_eq!(
        fs::read(extract.join("usr/bin/rustpad"))
            .unwrap()
            .as_slice(),
        fixture_bytes.as_slice(),
        "packaged executable must match the supplied bytes exactly"
    );
    let desktop = fs::read_to_string(
        extract.join("usr/share/applications/io.github.rustpad.RustPad.desktop"),
    )
    .expect("desktop launcher is packaged");
    assert!(desktop.contains("Exec=rustpad %F"));
    assert!(desktop.contains("Icon=io.github.rustpad.RustPad"));
    assert!(desktop.contains("Type=Application"));
    assert!(extract
        .join("usr/share/icons/hicolor/scalable/apps/io.github.rustpad.RustPad.svg")
        .is_file());
    assert!(extract.join("usr/share/doc/rustpad/copyright").is_file());
    let build_info = fs::read_to_string(extract.join("usr/share/doc/rustpad/build-info")).unwrap();
    assert!(build_info.contains("Version: 0.5.1"));
    assert!(build_info.contains("Target: ubuntu-24.04-amd64"));
    let hash_output = stdout_text(&run("sha256sum", &[fixture.to_str().unwrap()], &[], None));
    let binary_hash = hash_output.split_whitespace().next().unwrap();
    assert!(build_info.contains(&format!("Binary-SHA256: {binary_hash}")));

    for (field, expected) in [
        ("Package", "rustpad"),
        ("Version", "0.5.1"),
        ("Architecture", "amd64"),
        ("X-RustPad-Target", "ubuntu-24.04-amd64"),
        ("X-RustPad-Binary-SHA256", binary_hash),
    ] {
        let field_out = run(
            "dpkg-deb",
            &["-f", deb_a.to_str().unwrap(), field],
            &[],
            None,
        );
        assert_success(&field_out, "dpkg-deb -f");
        assert_eq!(
            stdout_text(&field_out).trim(),
            expected,
            "control field {field}"
        );
    }
    let depends = stdout_text(&run(
        "dpkg-deb",
        &["-f", deb_a.to_str().unwrap(), "Depends"],
        &[],
        None,
    ));
    assert!(
        depends.contains("libgtk-4-1 (>= 4.8)"),
        "depends: {depends}"
    );
    assert!(depends.contains("libgtksourceview-5-0 (>= 5.6)"));
    assert!(depends.contains("libc6"), "depends: {depends}");

    let control_dir = tmp.join("control");
    let control_extracted = run(
        "dpkg-deb",
        &["-e", deb_a.to_str().unwrap(), control_dir.to_str().unwrap()],
        &[],
        None,
    );
    assert_success(&control_extracted, "dpkg-deb -e");
    for destructive_script in ["preinst", "postinst", "prerm", "postrm"] {
        assert!(
            !control_dir.join(destructive_script).exists(),
            "unexpected maintainer script: {destructive_script}"
        );
    }
    let listing = stdout_text(&run(
        "dpkg-deb",
        &["-c", deb_a.to_str().unwrap()],
        &[],
        None,
    ));
    assert!(!listing.contains(".local/state"));
    assert!(!listing.contains("usr/share/rustpad"));
    assert!(listing.contains("./usr/bin/rustpad"));
    assert!(listing.contains("./usr/share/applications/io.github.rustpad.RustPad.desktop"));

    // Failure paths must fail clearly and must not leave a package behind.
    let missing = run(
        "bash",
        &[
            "scripts/package-deb/build.sh",
            "--binary",
            tmp.join("missing-binary").to_str().unwrap(),
            "--version",
            "0.5.1",
            "--output-dir",
            tmp.join("bad-out").to_str().unwrap(),
        ],
        &[],
        Some(&root),
    );
    assert!(!missing.status.success());
    assert!(!tmp.join("bad-out/rustpad_0.5.1_amd64.deb").exists());

    let invalid_version = run(
        "bash",
        &[
            "scripts/package-deb/build.sh",
            "--binary",
            fixture.to_str().unwrap(),
            "--version",
            "v1.0.0",
            "--output-dir",
            tmp.join("bad-version").to_str().unwrap(),
        ],
        &[],
        Some(&root),
    );
    assert!(!invalid_version.status.success());
}

/// Regression for signed flat-repository publishing: relative package paths,
/// a scoped Signed-By source file, APT-verifiable InRelease metadata, rejection
/// of an unrelated key, replacement of an older index by a newer upgrade, and
/// failure preservation of the previous repository on a bad fingerprint.
#[test]
fn t100_publish_apt_signs_flat_repo_and_rejects_untrusted_key() {
    let root = repo_root();
    let tmp = TempDir::new("apt");

    let trusted_home = tmp.join("gnupg-trusted");
    let trusted_fpr = generate_gpg_key(
        &trusted_home,
        "RustPad T100 Trusted <trusted@rustpad.invalid>",
    );
    let untrusted_home = tmp.join("gnupg-untrusted");
    let untrusted_fpr = generate_gpg_key(
        &untrusted_home,
        "RustPad T100 Untrusted <untrusted@rustpad.invalid>",
    );
    assert_ne!(trusted_fpr, untrusted_fpr);

    let packages_v1 = tmp.join("packages-v1");
    let packages_v2 = tmp.join("packages-v2");
    fs::create_dir_all(&packages_v1).unwrap();
    fs::create_dir_all(&packages_v2).unwrap();
    let deb_v1 = build_fixture_deb(&root, &tmp, "v1", "0.5.1", b"#!/bin/sh\nexit 0\n");
    let deb_v2 = build_fixture_deb(
        &root,
        &tmp,
        "v2",
        "0.5.2",
        b"#!/bin/sh\nexit 0\n# v2 fixture\n",
    );
    fs::copy(&deb_v1, packages_v1.join(deb_v1.file_name().unwrap())).unwrap();
    fs::copy(&deb_v2, packages_v2.join(deb_v2.file_name().unwrap())).unwrap();

    let repo = tmp.join("repo");
    fs::create_dir_all(&repo).unwrap();
    set_mode(&repo, 0o755);

    let first = publish_repo(&root, &trusted_home, &trusted_fpr, &packages_v1, &repo);
    assert_success(&first, "publish-apt.sh first index");
    assert!(stdout_text(&first).contains("suite: ./"));
    assert!(stdout_text(&first).contains("component: flat"));
    assert!(stdout_text(&first).contains("package: rustpad"));

    for file in [
        "Packages",
        "Packages.gz",
        "Release",
        "Release.gpg",
        "InRelease",
        "rustpad-archive-keyring.gpg",
        "rustpad-archive-keyring.asc",
        "rustpad.sources",
        "rustpad.list",
        "repository.meta",
        "pool/rustpad_0.5.1_amd64.deb",
    ] {
        assert!(repo.join(file).is_file(), "missing repository file {file}");
    }
    let packages_index = fs::read_to_string(repo.join("Packages")).unwrap();
    assert!(packages_index.contains("Package: rustpad"));
    assert!(packages_index.contains("Version: 0.5.1"));
    assert!(packages_index.contains("Filename: pool/rustpad_0.5.1_amd64.deb"));
    assert!(!packages_index.contains("Filename: http"));
    assert!(!packages_index.contains("Filename: /"));
    let sources = fs::read_to_string(repo.join("rustpad.sources")).unwrap();
    assert!(sources.contains("Suites: ./"));
    assert!(sources.contains("Signed-By: /etc/apt/keyrings/rustpad-archive-keyring.gpg"));
    let public_key = fs::read_to_string(repo.join("rustpad-archive-keyring.asc")).unwrap();
    assert!(public_key.contains("BEGIN PGP PUBLIC KEY BLOCK"));
    assert!(!public_key.contains("BEGIN PGP PRIVATE KEY"));

    let keyring = repo.join("rustpad-archive-keyring.gpg");
    let verified = run(
        "gpgv",
        &[
            "--keyring",
            keyring.to_str().unwrap(),
            repo.join("InRelease").to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert_success(&verified, "gpgv trusted InRelease");

    let wrong_keyring = tmp.join("wrong-keyring.gpg");
    let exported = Command::new("gpg")
        .env("GNUPGHOME", &untrusted_home)
        .args(["--batch", "--yes", "--export", "--output"])
        .arg(&wrong_keyring)
        .arg(&untrusted_fpr)
        .output()
        .expect("export untrusted key");
    assert_success(&exported, "export untrusted key");
    let rejected = run(
        "gpgv",
        &[
            "--keyring",
            wrong_keyring.to_str().unwrap(),
            repo.join("InRelease").to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(
        !rejected.status.success(),
        "unrelated key must not verify the RustPad InRelease"
    );

    let first_inrelease = fs::read(repo.join("InRelease")).unwrap();
    let second = publish_repo(&root, &trusted_home, &trusted_fpr, &packages_v2, &repo);
    assert_success(&second, "publish-apt.sh second index");
    assert_ne!(
        fs::read(repo.join("InRelease")).unwrap(),
        first_inrelease,
        "publishing v0.5.2 must replace signed metadata for v0.5.1"
    );
    let packages_index = fs::read_to_string(repo.join("Packages")).unwrap();
    assert!(packages_index.contains("Version: 0.5.2"));
    assert!(!packages_index.contains("Version: 0.5.1"));
    assert!(repo.join("pool/rustpad_0.5.2_amd64.deb").is_file());
    assert!(!repo.join("pool/rustpad_0.5.1_amd64.deb").exists());

    // A bad key fingerprint must fail before touching the previously good
    // repository, so retries never publish an unsigned or mixed index.
    let preserved_inrelease = fs::read(repo.join("InRelease")).unwrap();
    let preserved_packages = fs::read(repo.join("Packages")).unwrap();
    let bad = publish_repo(
        &root,
        &trusted_home,
        "0000000000000000000000000000000000000000",
        &packages_v1,
        &repo,
    );
    assert!(!bad.status.success());
    assert_eq!(
        fs::read(repo.join("InRelease")).unwrap(),
        preserved_inrelease
    );
    assert_eq!(fs::read(repo.join("Packages")).unwrap(), preserved_packages);

    if tool_present("apt-get") && tool_present("apt-cache") {
        let apt_ok = tmp.join("apt-ok");
        let updated = apt_command("apt-get", &apt_ok, &repo, &keyring)
            .arg("update")
            .output()
            .expect("spawn apt-get update trusted");
        assert_success(&updated, "APT update with scoped Signed-By key");
        let policy = apt_command("apt-cache", &apt_ok, &repo, &keyring)
            .arg("policy")
            .arg("rustpad")
            .output()
            .expect("spawn apt-cache policy");
        assert_success(&policy, "apt-cache policy");
        let policy_text = stdout_text(&policy);
        assert!(
            policy_text.contains("Candidate: 0.5.2"),
            "APT must see the upgraded candidate: {policy_text}"
        );

        let apt_bad = tmp.join("apt-untrusted");
        let rejected_apt = apt_command("apt-get", &apt_bad, &repo, &wrong_keyring)
            .arg("update")
            .output()
            .expect("spawn apt-get update untrusted");
        assert!(
            !rejected_apt.status.success(),
            "APT must reject signed metadata when Signed-By names an untrusted key"
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&rejected_apt.stdout),
            String::from_utf8_lossy(&rejected_apt.stderr)
        );
        assert!(
            combined.contains("NO_PUBKEY")
                || combined.contains("not signed")
                || combined.contains("couldn't be verified"),
            "unexpected APT untrusted-key diagnostic: {combined}"
        );
    }
}

/// The workflow-facing staged check must execute the same packaging and
/// publisher procedure end to end, including two signed indices and untrusted
/// key rejection, without touching repository signing secrets.
#[test]
fn t100_staged_check_covers_signed_indices_and_untrusted_key() {
    let root = repo_root();
    let output = run(
        "bash",
        &["scripts/package-deb/staged-check.sh"],
        &[("SOURCE_DATE_EPOCH", TEST_EPOCH)],
        Some(&root),
    );
    assert_success(&output, "staged-check.sh");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("staged-check: ok"), "output: {text}");
    assert!(
        text.contains("untrusted key rejected"),
        "staged check must prove untrusted-key rejection: {text}"
    );
}

/// Static deployment guardrails for the public publisher: opt-in only, release
/// asset allowlist, authorized signing key from secrets, private key isolated
/// outside the workspace, staged checks always run, and no committed key.
#[test]
fn t100_publish_workflow_is_opt_in_and_uses_authorized_signing_key() {
    let root = repo_root();
    let workflow = fs::read_to_string(root.join(".github/workflows/publish-apt.yml")).unwrap();
    assert!(workflow.contains("release:"));
    assert!(workflow.contains("types: [published]"));
    assert!(workflow.contains("vars.RUSTPAD_APT_PUBLISH_ENABLED == 'true'"));
    assert!(workflow.contains("secrets.RUSTPAD_APT_SIGNING_KEY"));
    assert!(workflow.contains("vars.RUSTPAD_APT_KEY_FINGERPRINT"));
    assert!(workflow.contains("scripts/package-deb/staged-check.sh"));
    assert!(workflow.contains("scripts/package-deb/publish-apt.sh"));
    assert!(workflow.contains("actions/upload-pages-artifact"));
    assert!(workflow.contains("actions/deploy-pages"));
    assert!(workflow.contains("RUNNER_TEMP"));
    assert!(workflow.contains("trap cleanup EXIT"));
    assert!(workflow.contains("dpkg-deb -f"));
    assert!(workflow.contains("rustpad_"));
    assert!(!workflow.contains("BEGIN PGP PRIVATE KEY BLOCK"));
    assert!(!workflow.contains("export-secret"));
    assert!(!workflow.contains("set -x"));

    let sources = fs::read_to_string(root.join("packaging/deb/rustpad.sources")).unwrap();
    assert!(sources.contains("Suites: ./"));
    assert!(sources.contains("Signed-By: /etc/apt/keyrings/rustpad-archive-keyring.gpg"));
    let list = fs::read_to_string(root.join("packaging/deb/rustpad.list")).unwrap();
    assert!(list.contains("[signed-by=/etc/apt/keyrings/rustpad-archive-keyring.gpg]"));
    assert!(list.contains(" ./"));

    let control = fs::read_to_string(root.join("packaging/deb/control.in")).unwrap();
    assert!(control.contains("libgtk-4-1 (>= 4.8)"));
    assert!(control.contains("libgtksourceview-5-0 (>= 5.6)"));
    assert!(control.contains("X-RustPad-Target: ubuntu-24.04-amd64"));
    assert!(control.contains("@BINARY_SHA256@"));

    for script in [
        "scripts/package-deb/build.sh",
        "scripts/package-deb/publish-apt.sh",
        "scripts/package-deb/staged-check.sh",
    ] {
        let path = root.join(script);
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("#!/usr/bin/env bash"),
            "{script} has bash shebang"
        );
        assert!(text.contains("set -euo pipefail"), "{script} fails closed");
    }
}
