//! T101 documentation checks.
//!
//! These tests verify the user and contributor guides as documentation: every
//! relative link resolves, every repository-relative path/command referenced in
//! backticks exists, required topics and acceptance answers are present, and
//! the documented default formatters, optional features, dirty-tab recovery and
//! invalid-settings behavior match the real modules.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn read_repo(relative: &str) -> String {
    let path = workspace_root().join(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("could not read {}: {error}", path.display());
    })
}

fn markdown_files(root: &Path, relative_dir: &str) -> Vec<(PathBuf, String)> {
    fn visit(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("could not read {}: {error}", dir.display()))
            .map(|entry| entry.expect("directory entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                visit(root, &path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
                let text = fs::read_to_string(&path)
                    .unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()));
                out.push((path.strip_prefix(root).unwrap().to_path_buf(), text));
            }
        }
    }
    let mut files = Vec::new();
    visit(root, &root.join(relative_dir), &mut files);
    files
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn heading_slugs(markdown: &str) -> BTreeSet<String> {
    let mut slugs = BTreeSet::new();
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('#') {
            continue;
        }
        let heading = trimmed.trim_start_matches('#').trim().to_ascii_lowercase();
        let mut slug = String::new();
        for ch in heading.chars() {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                slug.push(ch);
            } else if ch.is_whitespace() {
                slug.push('-');
            }
        }
        if !slug.is_empty() {
            slugs.insert(slug);
        }
    }
    slugs
}

fn markdown_links(text: &str) -> Vec<String> {
    let mut links = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b']' && bytes[index + 1] == b'(' {
            let start = index + 2;
            if let Some(relative_end) = text[start..].find(')') {
                let end = start + relative_end;
                let mut target = text[start..end].trim();
                if target.starts_with('<') && target.ends_with('>') && target.len() >= 2 {
                    target = &target[1..target.len() - 1];
                }
                let target = target.split_whitespace().next().unwrap_or("").trim();
                if !target.is_empty() {
                    links.push(target.to_owned());
                }
                index = end + 1;
                continue;
            }
        }
        index += text[index..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
    }
    links
}

fn check_link(root: &Path, source: &Path, target: &str) {
    if target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with("mailto:")
        || target.starts_with("tel:")
    {
        return;
    }
    let (path_part, anchor) = match target.split_once('#') {
        Some((path, anchor)) => (path, Some(anchor)),
        None => (target, None),
    };
    let resolved = if path_part.is_empty() {
        root.join(source)
    } else {
        let base = root
            .join(source)
            .parent()
            .expect("markdown file parent")
            .to_path_buf();
        normalize(&base.join(path_part))
    };
    assert!(
        resolved.exists(),
        "{} links to missing path `{target}` (resolved {})",
        source.display(),
        resolved.display()
    );
    if let Some(anchor) = anchor.filter(|anchor| !anchor.is_empty()) {
        if resolved.extension().and_then(|ext| ext.to_str()) == Some("md") {
            let markdown = fs::read_to_string(&resolved).expect("linked markdown readable");
            assert!(
                heading_slugs(&markdown).contains(&anchor.to_ascii_lowercase()),
                "{} links to missing heading `#{anchor}` in {}",
                source.display(),
                resolved.display()
            );
        }
    }
}

fn backtick_spans(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'`' {
            index += text[index..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
            continue;
        }
        let start_run = index;
        let mut ticks = 0;
        while start_run + ticks < bytes.len() && bytes[start_run + ticks] == b'`' {
            ticks += 1;
        }
        let content_start = start_run + ticks;
        let mut scan = content_start;
        let mut found = None;
        while scan < bytes.len() {
            if bytes[scan] == b'`' {
                let run_start = scan;
                let mut run = 0;
                while run_start + run < bytes.len() && bytes[run_start + run] == b'`' {
                    run += 1;
                }
                if run == ticks {
                    found = Some((run_start, run_start + run));
                    break;
                }
                scan = run_start + run;
            } else {
                scan += text[scan..].chars().next().map(char::len_utf8).unwrap_or(1);
            }
        }
        if let Some((close_start, close_end)) = found {
            spans.push(&text[content_start..close_start]);
            index = close_end;
        } else {
            index = content_start;
        }
    }
    spans
}

fn referenced_repo_paths(text: &str) -> BTreeSet<String> {
    const PREFIXES: [&str; 8] = [
        "scripts/",
        "docs/",
        "resources/",
        "crates/",
        "packaging/",
        "tests/",
        "benchmarks/",
        "fixtures/",
    ];
    let mut paths = BTreeSet::new();
    for span in backtick_spans(text) {
        for raw in span.split_whitespace() {
            let token = raw
                .trim_matches(|ch: char| {
                    matches!(
                        ch,
                        '"' | '\'' | '`' | '(' | ')' | '[' | ']' | ',' | ';' | ':'
                    )
                })
                .trim_end_matches('.');
            let token = token.strip_prefix("./").unwrap_or(token);
            let is_path = PREFIXES.iter().any(|prefix| token.starts_with(prefix))
                || matches!(token, "Cargo.toml" | "Cargo.lock" | "README.md");
            if !is_path
                || token.contains(['*', '<', '>', '=', '$', '~', '\\'])
                || token.contains("..")
                || token.contains("::")
            {
                continue;
            }
            paths.insert(token.to_owned());
        }
    }
    paths
}

fn fenced_bash_commands(text: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut in_bash = false;
    let mut pending = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(language) = trimmed.strip_prefix("```") {
            if in_bash {
                in_bash = false;
                if !pending.trim().is_empty() {
                    commands.push(std::mem::take(&mut pending));
                }
            } else {
                in_bash = language.trim().eq_ignore_ascii_case("bash");
            }
            continue;
        }
        if !in_bash {
            continue;
        }
        if trimmed.starts_with('#') || (trimmed.is_empty() && pending.is_empty()) {
            continue;
        }
        if let Some(without_continuation) = trimmed.strip_suffix('\\') {
            pending.push_str(without_continuation);
            pending.push(' ');
            continue;
        }
        pending.push_str(trimmed);
        if !pending.trim().is_empty() {
            commands.push(std::mem::take(&mut pending));
        }
    }
    assert!(
        !in_bash && pending.trim().is_empty(),
        "unclosed bash code fence"
    );
    commands
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustpad-t101-{tag}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp directory");
    dir
}

#[test]
fn t101_guides_cover_required_topics_links_and_commands() {
    let root = workspace_root();
    let mut files = markdown_files(&root, "docs/user");
    files.extend(markdown_files(&root, "docs/contributing"));
    assert!(files.len() >= 18, "expected user and contributor guides");

    let user_files: BTreeSet<String> = markdown_files(&root, "docs/user")
        .into_iter()
        .map(|(path, _)| path.to_string_lossy().into_owned())
        .collect();
    for required in [
        "docs/user/README.md",
        "docs/user/installation.md",
        "docs/user/preferences.md",
        "docs/user/menus.md",
        "docs/user/shortcuts.md",
        "docs/user/formatting.md",
        "docs/user/recovery.md",
        "docs/user/encodings.md",
        "docs/user/log-mode.md",
        "docs/user/macros.md",
        "docs/user/user-commands.md",
        "docs/user/extensions.md",
        "docs/user/performance.md",
        "docs/user/differences.md",
        "docs/user/notices.md",
        "docs/contributing/README.md",
        "docs/contributing/ubuntu-development.md",
        "docs/contributing/architecture.md",
        "docs/contributing/packaging.md",
    ] {
        let path = root.join(required);
        assert!(path.is_file(), "missing guide {required}");
        if required.starts_with("docs/user/") {
            assert!(
                user_files.contains(required),
                "guide {required} was not discovered"
            );
        }
    }

    let expectations: [(&str, &[&str]); 14] = [
        (
            "docs/user/installation.md",
            &[
                "Ubuntu",
                "Build from source",
                "sudo apt install ./rustpad_1.0.0_amd64.deb",
                "gtk-launch io.github.rustpad.RustPad",
                "sudo apt purge rustpad",
                "User data is preserved on removal and purge",
                "resources/desktop/io.github.rustpad.RustPad.desktop",
            ],
        ),
        (
            "docs/user/menus.md",
            &["## File", "## Edit", "## View", "## Tools", "## Help"],
        ),
        (
            "docs/user/shortcuts.md",
            &["Ctrl+Alt+F", "Ctrl+Shift+S", "[keyboard.shortcuts]"],
        ),
        (
            "docs/user/formatting.md",
            &[
                "json_formatter = true",
                "xml_formatter = true",
                "Ctrl+Alt+F",
                "Ctrl+Alt+M",
                "Ctrl+Alt+V",
            ],
        ),
        (
            "docs/user/recovery.md",
            &[
                "workspace.state",
                "journal/drafts/",
                "**Restore**",
                "**Later**",
                "**Discard**",
                "opens **both** versions",
                "does **not** delete",
            ],
        ),
        (
            "docs/user/encodings.md",
            &[
                "Windows-1254",
                "UTF-16 LE",
                "ISO-8859-9",
                "Line Endings",
                "Unrepresentable",
            ],
        ),
        (
            "docs/user/log-mode.md",
            &[
                "Follow Log",
                "Pause Following",
                "Stop Following",
                "Filter Log",
                "5,000 lines",
            ],
        ),
        (
            "docs/user/performance.md",
            &[
                "8 MiB",
                "256 KiB",
                "32 KiB",
                "docs/performance/roadmap.md",
                "2.77 s",
            ],
        ),
        (
            "docs/user/macros.md",
            &[
                "1,000 steps",
                "1,000 repetitions",
                "one Undo",
                "read-only",
                "active document",
            ],
        ),
        (
            "docs/user/extensions.md",
            &[
                "optional, opt-in",
                "no extensions",
                "no capabilities",
                "Protocol",
                "capabilities",
                "worker thread",
            ],
        ),
        (
            "docs/user/differences.md",
            &[
                "Known feature differences",
                "extension host is optional",
                "Macros",
                "Large-file",
                "Windows-1254",
            ],
        ),
        (
            "docs/contributing/ubuntu-development.md",
            &[
                "cargo build --locked --release --bin rustpad",
                "bash scripts/ci/check.sh",
                "xvfb-run -a cargo test --locked --workspace -- --test-threads=1",
                "t101_guides",
            ],
        ),
        (
            "docs/user/notices.md",
            &[
                "Cargo.lock",
                "GTK 4",
                "GtkSourceView 5",
                "PCRE2",
                "## Bundled resources",
            ],
        ),
        (
            "docs/contributing/architecture.md",
            &["CommandRegistry", "read-only", "t101_guides"],
        ),
    ];
    for (relative, needles) in expectations {
        let text = read_repo(relative);
        for needle in needles {
            assert!(
                text.contains(needle),
                "{relative} is missing required documentation text `{needle}`"
            );
        }
    }

    // Packaging commands must document the exact non-interactive contract and
    // the required public-publishing/data-preservation rules.
    let packaging = read_repo("docs/contributing/packaging.md");
    for needle in [
        "scripts/package-deb/build.sh --binary target/release/rustpad --version 1.0.0 --output-dir dist",
        "scripts/package-deb/publish-apt.sh --packages-dir dist --output-dir apt-repo --key-fingerprint",
        "rustpad_VERSION_amd64.deb",
        "Signed-By",
        "InRelease",
        "relative package",
        "Public publishing remains **disabled until the repository opts in**",
        "keeps the private signing key out of the source tree, build artifacts and",
        "user data",
        "untrusted key",
    ] {
        assert!(
            packaging.contains(needle),
            "packaging guide is missing `{needle}`"
        );
    }

    let allowed_programs: BTreeSet<&str> = [
        "apt",
        "bash",
        "cargo",
        "cd",
        "chmod",
        "curl",
        "export",
        "git",
        "gpg",
        "gtk-launch",
        "install",
        "rm",
        "rustpad",
        "sha256sum",
        "source",
        "sudo",
        "xvfb-run",
        "./target/release/rustpad",
    ]
    .into_iter()
    .collect();

    for (relative, text) in &files {
        for link in markdown_links(text) {
            check_link(&root, relative, &link);
        }
        for repo_path in referenced_repo_paths(text) {
            let path = root.join(&repo_path);
            assert!(
                path.exists(),
                "{} references missing repository path `{repo_path}`",
                relative.display()
            );
        }
        for command in fenced_bash_commands(text) {
            let mut words = command.split_whitespace();
            let mut program = words.next().unwrap_or("");
            if program == "sudo" {
                program = words.next().unwrap_or("");
            }
            if program.contains('=') {
                continue;
            }
            if program.starts_with("scripts/") {
                let script = root.join(program);
                assert!(
                    script.is_file(),
                    "{} runs missing script `{program}`",
                    relative.display()
                );
                continue;
            }
            assert!(
                allowed_programs.contains(program),
                "{} documents unexpected command `{program}` in `{command}`",
                relative.display()
            );
            if program == "bash" {
                if let Some(script) = words.next().filter(|word| word.starts_with("scripts/")) {
                    assert!(
                        root.join(script).is_file(),
                        "{} runs missing script `{script}`",
                        relative.display()
                    );
                }
            }
        }
    }
}

#[test]
fn t101_default_formatters_and_optional_features_are_identified() {
    use rustpad_contracts::Language;

    let defaults = rustpad_settings::config::Settings::default();
    assert!(defaults.tools.json_formatter);
    assert!(defaults.tools.xml_formatter);
    assert!(defaults.formatter_enabled(rustpad_settings::config::FormatterKind::Json));
    assert!(defaults.formatter_enabled(rustpad_settings::config::FormatterKind::Xml));

    let json = rustpad_tools::formatter_for(Language::Json).expect("default JSON formatter");
    let xml = rustpad_tools::formatter_for(Language::Xml).expect("default XML formatter");
    assert_eq!(json.pretty_print("{\"a\":1}").unwrap(), "{\n  \"a\": 1\n}");
    assert!(json.validate("[1, 2]").is_ok());
    assert!(xml.validate("<root><a/></root>").is_ok());
    assert_eq!(
        rustpad_tools::minify_json("{\n  \"a\": [1, 2]\n}").unwrap(),
        "{\"a\":[1,2]}"
    );
    assert!(rustpad_tools::formatter_for(Language::Rust).is_none());

    let template = rustpad_settings::config::DEFAULT_SETTINGS_TOML;
    assert!(template.contains("json_formatter = true"));
    assert!(template.contains("xml_formatter = true"));
    assert!(template.contains("toolbar_actions = [\"new-tab\", \"open\", \"save\", \"undo\", \"redo\", \"pretty-print\", \"validate\"]"));

    let readme = read_repo("docs/user/README.md");
    assert!(readme.contains("Which formatters are enabled by default?"));
    assert!(readme.contains(
        "JSON and XML formatting, minification and validation are **built in and enabled"
    ));
    assert!(readme.contains("How do I restore a dirty tab?"));
    assert!(readme.contains("Which features are optional?"));

    let formatting = read_repo("docs/user/formatting.md");
    assert!(formatting.contains("## Default formatters: JSON and XML"));
    assert!(formatting.contains("`JsonFormatter`"));
    assert!(formatting.contains("`XmlFormatter`"));

    // The optional extension host is genuinely off by default and the built-in
    // boundary still lists the default features.
    let host = rustpad_extensions::api::ExtensionHostConfig::default();
    assert_eq!(host.enabled_extensions().count(), 0);
    assert!(host.granted_capabilities().is_empty());
    let builtins = rustpad_extensions::api::builtin_features();
    for id in [
        "format.json",
        "format.xml",
        "preferences.settings",
        "preferences.shortcuts",
        "preferences.toolbar",
        "macros.replay",
        "commands.user",
        "extensions.opt-in",
    ] {
        assert!(
            builtins.iter().any(|feature| feature.id == id),
            "missing built-in feature {id}"
        );
    }

    let extensions = read_repo("docs/user/extensions.md");
    assert!(extensions
        .contains("default `ExtensionHostConfig` enables **no extensions** and grants **no"));
    assert!(extensions.contains("capabilities"));
    let user_commands = read_repo("docs/user/user-commands.md");
    assert!(user_commands.contains("launched only through an explicit editor"));
    assert!(user_commands.contains("argv"));
    assert!(user_commands.contains("timeout_ms"));
    let macros = read_repo("docs/user/macros.md");
    assert!(macros.contains("one Undo"));
    assert!(macros.contains("read-only"));
}

#[test]
fn t101_documented_dirty_tab_recovery_matches_real_journal_path() {
    use rustpad_session::journal::{
        DraftMeta, Journal, RetentionPolicy, SnapshotOutcome, SnapshotRequest,
    };
    use rustpad_session::recovery::{draft_id_for, offer, RecoveryKind};
    use rustpad_session::state::{StateStore, TabKey, TabState, WorkspaceState};

    let doc = read_repo("docs/user/recovery.md");
    assert!(doc.contains("workspace.state"));
    assert!(doc.contains("journal/drafts/"));
    assert!(doc.contains("**Restore**"));
    assert!(doc.contains("**Later**"));
    assert!(doc.contains("**Discard**"));
    assert!(doc.contains("recovery content stays on disk until"));
    assert!(doc.contains("opens **both** versions"));

    let root = temp_dir("recovery");
    let profile = root.join("profile");
    let docs = root.join("docs");
    fs::create_dir_all(&docs).unwrap();
    let file = docs.join("notes.txt");
    fs::write(&file, "original disk\n").unwrap();

    let mut state = WorkspaceState::default();
    state.tabs.push(TabState::file(TabKey(1), &file));
    state.active = Some(TabKey(1));
    StateStore::open(&profile).unwrap().save(&state).unwrap();

    let journal_root = profile.join("journal");
    let journal = Journal::open(&journal_root, RetentionPolicy::default()).unwrap();
    let meta = DraftMeta::for_file(&file, "notes.txt");
    let outcome = journal
        .snapshot(SnapshotRequest {
            id: draft_id_for(TabKey(1)),
            source_revision: 1,
            meta: &meta,
            text: "dirty recovered İstanbul\n",
        })
        .unwrap();
    assert!(matches!(outcome, SnapshotOutcome::Written(_)));

    // A fresh process reloads workspace state + journal and joins them: the
    // dirty tab is offered with its recovered text and remains linked to tab 1.
    let loaded = StateStore::open(&profile).unwrap().load();
    let offered = offer(&journal, &loaded.state).unwrap();
    assert_eq!(offered.candidates.len(), 1);
    let candidate = &offered.candidates[0];
    assert_eq!(candidate.kind, RecoveryKind::Unsaved);
    assert_eq!(candidate.text(), "dirty recovered İstanbul\n");
    assert!(candidate.from_session);
    assert_eq!(candidate.tab.key, TabKey(1));

    // External disk change keeps both versions and does not overwrite the file
    // while offering recovery.
    fs::write(&file, "changed on disk\n").unwrap();
    let changed = offer(&journal, &loaded.state).unwrap();
    assert_eq!(changed.candidates.len(), 1);
    assert_eq!(changed.candidates[0].kind, RecoveryKind::ExternallyChanged);
    assert_eq!(fs::read_to_string(&file).unwrap(), "changed on disk\n");
    assert_eq!(changed.candidates[0].text(), "dirty recovered İstanbul\n");

    // Offering/restoring never deletes the record; only a deliberate save or
    // discard removes it.
    let still_there = journal.recover().unwrap();
    assert!(still_there
        .drafts
        .iter()
        .any(|draft| draft.snapshot.text.as_str() == "dirty recovered İstanbul\n"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn t101_documented_invalid_settings_file_stays_on_disk_until_deliberate_save() {
    use rustpad_settings::config::{LoadStatus, Settings};

    let doc = read_repo("docs/user/preferences.md");
    assert!(doc.contains("stays on disk byte for byte unchanged until you"));
    assert!(doc.contains("preserving"));
    assert!(doc.contains("[keyboard.shortcuts]"));

    let root = temp_dir("settings");
    let invalid_path = root.join("settings.toml");
    let invalid = b"version = 1\n[editor\ntab_size = ???\n# user comment\n";
    fs::write(&invalid_path, invalid).unwrap();

    let loaded = Settings::load_from_path(&invalid_path);
    assert_eq!(loaded.status(), LoadStatus::InvalidSyntax);
    assert!(loaded.needs_repair());
    assert!(loaded.recovered_from_invalid_file());
    assert_eq!(
        fs::read(&invalid_path).unwrap(),
        invalid,
        "loading an invalid settings file must not rewrite it"
    );

    // A deliberate save is the only repair path and produces a valid file.
    let mut repair = Settings::load_from_path(&invalid_path);
    repair.save_to(&invalid_path).unwrap();
    assert_eq!(
        Settings::load_from_path(&invalid_path).status(),
        LoadStatus::Loaded
    );

    // Valid files preserve compatible unknown keys, tables and comments when
    // known values are deliberately saved.
    let compatible_path = root.join("compatible.toml");
    let compatible = b"version = 1\nfuture_key = \"kept\"\n# keep this comment\n[editor]\ntab_size = 4\n\n[future_section]\nanswer = 42\n";
    fs::write(&compatible_path, compatible).unwrap();
    let mut loaded = Settings::load_from_path(&compatible_path);
    assert_eq!(loaded.status(), LoadStatus::Loaded);
    loaded.settings_mut().editor.tab_size = 8;
    loaded.save_to(&compatible_path).unwrap();
    let saved = fs::read_to_string(&compatible_path).unwrap();
    assert!(saved.contains("future_key = \"kept\""));
    assert!(saved.contains("# keep this comment"));
    assert!(saved.contains("[future_section]"));
    assert!(saved.contains("answer = 42"));
    assert!(saved.contains("tab_size = 8"));

    let _ = fs::remove_dir_all(&root);
}
