use super::*;
use rustpad_contracts::{DocumentId, Revision};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let sequence = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rustpad-t096-{}-{sequence}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test directory");
        Self { path }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn existing_program(candidates: &[&str]) -> PathBuf {
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(candidates.last().copied().unwrap_or("echo")))
}

fn echo_program() -> PathBuf {
    existing_program(&["/bin/echo", "/usr/bin/echo", "echo"])
}

fn sh_program() -> PathBuf {
    existing_program(&["/bin/sh", "/usr/bin/sh", "sh"])
}

#[test]
fn t096_preview_shows_invocation_working_directory_and_argument_array() {
    let command = UserCommand::new("/usr/bin/echo")
        .with_name("Echo test")
        .with_args(["hello world", "it's fine", "İstanbul", "{file}"])
        .with_working_directory("/tmp/çalışma alanı");
    let context = DocumentContext::new("/tmp/İstanbul belgesi.txt");
    let invocation = command.invocation(&context).unwrap();
    assert_eq!(invocation.program, PathBuf::from("/usr/bin/echo"));
    assert_eq!(
        invocation.args,
        vec![
            OsString::from("hello world"),
            OsString::from("it's fine"),
            OsString::from("İstanbul"),
            OsString::from("/tmp/İstanbul belgesi.txt"),
        ]
    );
    assert_eq!(
        invocation.working_directory,
        Some(PathBuf::from("/tmp/çalışma alanı"))
    );
    let preview = invocation.preview();
    assert_eq!(preview, command.preview(&context).unwrap());
    assert!(
        preview.starts_with("cd '/tmp/çalışma alanı' && /usr/bin/echo "),
        "{preview}"
    );
    assert!(preview.contains("'hello world'"), "{preview}");
    assert!(preview.contains("'it'\\''s fine'"), "{preview}");
    assert!(preview.contains("'İstanbul'"), "{preview}");
    assert!(preview.contains("'/tmp/İstanbul belgesi.txt'"), "{preview}");
    assert_eq!(format!("{invocation}"), preview);
    assert!(command.uses_document_path());
    assert_eq!(command.display_name(), "Echo test");

    // Braces that are not exact placeholders stay literal in one argument.
    let literal = UserCommand::new("/usr/bin/jq")
        .with_arg("{a: .a}")
        .invocation(&DocumentContext::untitled())
        .unwrap();
    assert_eq!(literal.args, vec![OsString::from("{a: .a}")]);
}

#[test]
fn t096_echo_preserves_spaces_and_unicode_and_file_paths() {
    let dir = TestDir::new("echo İstanbul boşluk");
    let file = dir.path.join("iki  boşluk İstanbul.txt");
    fs::write(&file, "içerik").unwrap();

    let command = UserCommand::new(echo_program())
        .with_args(["hello  world", "Türkçe şehir", "--label=ünïcode iki"])
        .with_arg("{file}")
        .with_arg("--dir={dir}");
    let context = DocumentContext::new(&file);
    let result = command
        .run_explicit(&context, &Cancellation::default(), &RunLimits::default())
        .unwrap();
    assert!(
        result.is_success(),
        "{:?} {:?}",
        result.status,
        result.stderr
    );
    let expected = format!(
        "hello  world Türkçe şehir --label=ünïcode iki {} --dir={}",
        file.display(),
        dir.path.display()
    );
    assert_eq!(result.stdout.text.trim_end_matches('\n'), expected);
    assert_eq!(result.stdout.total_bytes as usize, result.stdout.text.len());
    assert!(!result.stdout.truncated);
    assert!(!result.stderr.truncated);
}

#[test]
fn t096_opening_document_never_launches_command() {
    let dir = TestDir::new("open doc");
    let document = dir.path.join("belge İstanbul.txt");
    let marker = dir.path.join("launched iki boşluk.txt");
    let original = "açılış içeriği";
    fs::write(&document, original).unwrap();

    let command = UserCommand::new(sh_program())
        .with_arg("-c")
        .with_arg("printf started > \"$1\"")
        .with_arg("rustpad-command")
        .with_arg(marker.to_string_lossy().into_owned());

    // Configuration, preview, naming, invocation preparation and opening a
    // document are all pure and never launch the configured program.
    let context = DocumentContext::new(&document);
    let preview = command.preview(&context).unwrap();
    assert!(preview.contains("printf started"), "{preview}");
    let _ = command.display_name();
    let _ = command.invocation(&context).unwrap();
    let opened = fs::read_to_string(&document).unwrap();
    assert_eq!(opened, original);
    assert!(!marker.exists());

    // Cancellation before the explicit action spawns nothing either.
    let cancelled = Cancellation::default();
    cancelled.cancel();
    let result = command
        .run_explicit(&context, &cancelled, &RunLimits::default())
        .unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert!(!marker.exists());
    assert_eq!(fs::read_to_string(&document).unwrap(), original);

    // Only the explicit run launches the configured program.
    let result = command
        .run_explicit(&context, &Cancellation::default(), &RunLimits::default())
        .unwrap();
    assert!(
        result.is_success(),
        "{:?} {:?}",
        result.status,
        result.stderr
    );
    assert!(marker.exists());
    assert_eq!(fs::read_to_string(&document).unwrap(), original);
}

#[test]
fn t096_nonzero_and_cancelled_runs_leave_contents_unchanged() {
    let version = Version {
        document: DocumentId(960),
        revision: Revision(4),
    };
    let original = "belge içeriği değişmemeli\n";
    let dir = TestDir::new("unchanged");
    let document = dir.path.join("belge.txt");
    fs::write(&document, original).unwrap();

    // Nonzero exit surfaces captured output and never produces an edit.
    let failing = UserCommand::new(sh_program())
        .with_arg("-c")
        .with_arg("printf 'partial output\\n'; printf 'failure detail\\n' >&2; exit 7");
    let result = failing
        .run_explicit(
            &DocumentContext::new(&document),
            &Cancellation::default(),
            &RunLimits::default(),
        )
        .unwrap();
    assert_eq!(
        result.status,
        RunStatus::Exited {
            code: Some(7),
            success: false
        }
    );
    assert_eq!(result.exit_code(), Some(7));
    assert!(!result.is_success());
    assert_eq!(result.stdout.text, "partial output\n");
    assert_eq!(result.stderr.text, "failure detail\n");
    assert!(result.status_message().contains("status 7"));
    assert_eq!(
        result
            .output_edit(version, 0..original.len())
            .into_edit(version),
        Ok(None)
    );
    assert_eq!(fs::read_to_string(&document).unwrap(), original);

    // Cancellation during execution kills the running process group.
    let marker = dir.path.join("cancel started");
    let blocking = UserCommand::new(sh_program())
        .with_arg("-c")
        .with_arg("printf 'started\\n'; : > \"$1\"; exec sleep 10")
        .with_arg("rustpad-command")
        .with_arg(marker.to_string_lossy().into_owned());
    let cancel = Cancellation::default();
    let cancel_thread = cancel.clone();
    let marker_thread = marker.clone();
    let started = Instant::now();
    let result = std::thread::scope(|scope| {
        let canceller = scope.spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !marker_thread.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            cancel_thread.cancel();
        });
        let result = blocking
            .run_explicit(
                &DocumentContext::new(&document),
                &cancel,
                &RunLimits::default(),
            )
            .unwrap();
        canceller.join().unwrap();
        result
    });
    assert_eq!(result.status, RunStatus::Cancelled);
    assert!(result.is_cancelled());
    assert_eq!(result.status_message(), "Command cancelled");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "cancellation took {:?}",
        started.elapsed()
    );
    assert_eq!(
        result
            .output_edit(version, 0..original.len())
            .into_edit(version),
        Ok(None)
    );
    assert_eq!(fs::read_to_string(&document).unwrap(), original);

    // A fresh explicit request with a fresh token can retry after cancellation.
    let retry = UserCommand::new(echo_program()).with_arg("retry ok");
    let retry_result = retry
        .run_explicit(
            &DocumentContext::new(&document),
            &Cancellation::default(),
            &RunLimits::default(),
        )
        .unwrap();
    assert!(retry_result.is_success());
    assert_eq!(retry_result.stdout.text, "retry ok\n");
}

#[test]
fn t096_output_and_runtime_are_bounded() {
    let big = "x".repeat(4096);
    let command = UserCommand::new(echo_program()).with_arg(big.clone());
    let limits = RunLimits::default()
        .with_max_output_bytes(64)
        .with_timeout(Duration::from_secs(2));
    let result = command
        .run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &limits,
        )
        .unwrap();
    assert!(result.is_success());
    assert!(result.stdout.truncated);
    assert_eq!(result.stdout.total_bytes, 4097);
    assert_eq!(result.stdout.text.len(), 64);
    assert_eq!(result.stdout.text, "x".repeat(64));
    assert!(!result.stderr.truncated);
    assert!(result.stderr.is_empty());

    let stderr_command = UserCommand::new(sh_program())
        .with_arg("-c")
        .with_arg("printf '%s' \"$1\" >&2")
        .with_arg("rustpad-command")
        .with_arg(big);
    let limits = RunLimits::default()
        .with_max_output_bytes(32)
        .with_timeout(Duration::from_secs(2));
    let result = stderr_command
        .run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &limits,
        )
        .unwrap();
    assert!(
        result.is_success(),
        "{:?} {:?}",
        result.status,
        result.stderr
    );
    assert!(!result.stdout.truncated);
    assert!(result.stderr.truncated);
    assert_eq!(result.stderr.total_bytes, 4096);
    assert_eq!(result.stderr.text.len(), 32);

    let slow = UserCommand::new(sh_program())
        .with_arg("-c")
        .with_arg("printf 'before timeout\\n'; exec sleep 10");
    let limits = RunLimits::default()
        .with_timeout(Duration::from_millis(400))
        .with_max_output_bytes(1024);
    let started = Instant::now();
    let result = slow
        .run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &limits,
        )
        .unwrap();
    assert!(result.is_timed_out());
    assert_eq!(result.status, RunStatus::TimedOut);
    assert!(result.status_message().contains("timed out"));
    assert_eq!(result.stdout.text, "before timeout\n");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "timeout took {:?}",
        started.elapsed()
    );
    assert!(result.duration < Duration::from_secs(3));
}

#[test]
fn t096_placeholder_working_directory_and_spawn_failures_are_surfaced() {
    // Missing file path is rejected at preparation time, before spawning.
    let needs_file = UserCommand::new(echo_program()).with_arg("{file}");
    assert_eq!(
        needs_file.invocation(&DocumentContext::untitled()),
        Err(InvocationError::MissingFilePath {
            placeholder: FILE_PLACEHOLDER
        })
    );
    assert!(matches!(
        needs_file.run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &RunLimits::default()
        ),
        Err(InvocationError::MissingFilePath {
            placeholder: FILE_PLACEHOLDER
        })
    ));
    let needs_dir = UserCommand::new(echo_program()).with_arg("{dir}");
    assert!(matches!(
        needs_dir.invocation(&DocumentContext::untitled()),
        Err(InvocationError::MissingFilePath {
            placeholder: DIR_PLACEHOLDER
        })
    ));
    let empty = UserCommand::new("");
    assert_eq!(
        empty.invocation(&DocumentContext::untitled()),
        Err(InvocationError::EmptyProgram)
    );

    // Working directory with spaces and Unicode is honored.
    let dir = TestDir::new("work İstanbul boşluk");
    let command = UserCommand::new(sh_program())
        .with_arg("-c")
        .with_arg("pwd -P")
        .with_working_directory(dir.path.clone());
    let result = command
        .run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &RunLimits::default(),
        )
        .unwrap();
    assert!(
        result.is_success(),
        "{:?} {:?}",
        result.status,
        result.stderr
    );
    let printed = PathBuf::from(result.stdout.text.trim_end_matches('\n'));
    assert_eq!(printed, fs::canonicalize(&dir.path).unwrap());

    // Missing program and missing working directory are surfaced, not panics.
    let missing_program = UserCommand::new(dir.path.join("yok böyle bir program"));
    let result = missing_program
        .run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &RunLimits::default(),
        )
        .unwrap();
    assert!(
        matches!(&result.status, RunStatus::SpawnFailed { .. }),
        "{:?}",
        result.status
    );
    assert!(result
        .status_message()
        .starts_with("Could not start command:"));
    assert_eq!(result.exit_code(), None);

    let missing_dir = UserCommand::new(echo_program())
        .with_arg("never")
        .with_working_directory(dir.path.join("missing çalışma"));
    let result = missing_dir
        .run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &RunLimits::default(),
        )
        .unwrap();
    assert!(
        matches!(&result.status, RunStatus::SpawnFailed { .. }),
        "{:?}",
        result.status
    );
    assert!(result.stdout.is_empty());
}

#[test]
fn t096_successful_output_edit_is_revision_guarded() {
    let source = Version {
        document: DocumentId(961),
        revision: Revision(2),
    };
    let result = UserCommand::new(echo_program())
        .with_arg("yeni içerik")
        .run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &RunLimits::default(),
        )
        .unwrap();
    assert!(result.is_success());
    let edit = output_edit(&result, source, 0..4)
        .into_edit(source)
        .unwrap()
        .unwrap();
    assert_eq!(edit.range, 0..4);
    assert_eq!(edit.replacement, "yeni içerik\n");
    let mut text = "eski".to_owned();
    text.replace_range(edit.range, &edit.replacement);
    assert_eq!(text, "yeni içerik\n");

    let stale = Version {
        document: source.document,
        revision: Revision(3),
    };
    assert_eq!(
        output_edit(&result, source, 0..4).into_edit(stale),
        Err(CommandError::StaleRevision)
    );
    let other = Version {
        document: DocumentId(962),
        revision: Revision(2),
    };
    assert_eq!(
        output_edit(&result, source, 0..4).into_edit(other),
        Err(CommandError::WrongDocument)
    );
}

#[cfg(unix)]
#[test]
fn t096_deadline_covers_pipes_inherited_by_a_helper() {
    let cmd = UserCommand::new(sh_program()).with_args(["-c", "sleep 3 &"]);
    let limits = RunLimits::default().with_timeout(Duration::from_millis(100));
    let result = cmd
        .run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &limits,
        )
        .unwrap();
    assert!(result.is_timed_out(), "{:?}", result.status);
    assert!(
        result.duration < Duration::from_secs(2),
        "{:?}",
        result.duration
    );
}

#[test]
fn t096_truncated_stdout_cannot_replace_document_text() {
    let source = Version {
        document: DocumentId(969),
        revision: Revision(1),
    };
    let limits = RunLimits::default().with_max_output_bytes(2);
    let result = UserCommand::new(echo_program())
        .with_arg("abcdef")
        .run_explicit(
            &DocumentContext::untitled(),
            &Cancellation::default(),
            &limits,
        )
        .unwrap();
    assert!(result.is_success());
    assert!(result.stdout.truncated);
    assert_eq!(result.stdout.text, "ab");
    assert_eq!(result.output_edit(source, 0..4).into_edit(source), Ok(None));
}
