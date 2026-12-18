# RustPad v1.0 customization and Ubuntu distribution

Keep the previous acceptance checks and platform compatibility. Use real
registered Rust tests with the lower-case ticket ID. T100 and T101 may put
focused registered tests in packaging/deb/tests.rs and docs/user/tests.rs.
T102 uses tests/release_matrix/mod.rs. The coordinator preregistered these
test paths before dispatch.

Preferences persist versioned TOML without dropping compatible unknown fields.
An invalid file stays on disk until the user deliberately saves a repair.
Apply view, shortcut, and toolbar previews reversibly. Base shortcuts and
the toolbar remain usable on a fresh or partially migrated profile. Macro
replay groups edits into one undo, checks the active document, and respects
read-only and cancellation.
Preferences and other window-wide actions must remain reachable while a
read-only large-file tab is active. Document actions must still refuse to
operate on that viewer's editor placeholder.

Launch configured user commands only through an explicit editor action.
Pass each argument directly to the process API. Surface failures and bound
output, runtime and cancellation. The optional extension host uses the
versioned messaging interface and explicit capability checks. Verify
document revisions when applying edits. Keep extension failures and slow
responses out of the GTK thread and keep all default functions intrinsic.

For T100 read plan/tickets/T100.md from the handoff copied into
docs/development-apt.md. Build a repeatable Ubuntu .deb with the desktop
launcher, icon, dependencies and build identity. Verify signed APT metadata,
install and upgrade in a disposable Ubuntu environment. Use the same
publisher procedure locally with a staging key and dummy release inputs.
The public publishing workflow must use the authorized repository signing
key, publish only approved GitHub Release assets, and keep the private key
out of the source tree, build artifacts and workflow logs. Document any
deployment step that needs repository setup. Keep public publishing disabled
until the repository opts in to signed publication. Always run the staged
checks, including rejection of an untrusted key. Preserve user data on removal.
The Ubuntu preflight already validated signed InRelease, scoped Signed-By,
and install, upgrade and purge over file: with networking disabled. The
independent matrix also tested a packaged v0.5.1 executable through Gio's
installed desktop entry, terminal launch with two files where the paths
contain spaces and Turkish text, draft recovery after upgrade, and preservation
of its files after purge. Run the same matrix with the actual packages.
Give the conductor documented non-interactive commands to package a verified
binary and sign two staged APT indices via the publishing script. Record the
resulting repository suite, component, package name and output paths. Package
install and cleanup run as root inside a disposable Ubuntu container with its
default capabilities so APT can drop privileges for downloads. The installed
editor runs as an unprivileged user on a virtual display.

The independent audit calls `scripts/package-deb/build.sh --binary FILE
--version VERSION --output-dir DIR`. It expects `rustpad_VERSION_amd64.deb`
and checks that the package embeds the supplied executable byte for byte.
It also calls `scripts/package-deb/publish-apt.sh --packages-dir DIR
--output-dir DIR --key-fingerprint FINGERPRINT` using a disposable GNUPGHOME.
This local mode builds a flat repository with relative package paths and an
InRelease that apt can verify with a scoped Signed-By key. Keep the public
workflow compatible with the same packaging and signing procedure.

T103 integrates preferences, actions, extension host and the release matrix.
Verify the real GTK shell with these tests: t103_live_preferences_apply_cancel_and_restart,
t103_live_theme_shortcut_and_toolbar, t103_live_macros_and_user_commands
and t103_live_extension_enable_invoke_and_disable. Run the package install,
upgrade and removal paths from a clean Ubuntu environment, including menu
launch and multiple files. Update the workspace release version and the
expected version in t036_ubuntu_evidence. Describe v1.0.0, Ubuntu installation
and supported features in README.md, and write the release evidence in
docs/releases/v10.md.
