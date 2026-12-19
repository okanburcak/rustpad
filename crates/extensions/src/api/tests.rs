use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use super::*;

const EXTENSION_ID: &str = "mock.extension";
const EDIT_COMMAND: &str = "mock.uppercase";
const READ_COMMAND: &str = "mock.inspect";

fn caps(capabilities: &[Capability]) -> CapabilitySet {
    capabilities.iter().copied().collect()
}

#[derive(Clone)]
enum Behavior {
    Complete(String),
    Uppercase,
    Proposal(EditProposal),
    WithoutSelection,
    SelectionOnly(Option<TextRange>),
    Sleep(Duration),
    Wait(mpsc::Sender<()>, Arc<Mutex<mpsc::Receiver<()>>>),
    Fail(String),
    Panic,
}

struct MockExtension {
    protocol: ProtocolVersion,
    capabilities: CapabilitySet,
    behavior: Behavior,
    invocations: Arc<AtomicUsize>,
}

impl MockExtension {
    fn new(behavior: Behavior, capabilities: CapabilitySet) -> (Self, Arc<AtomicUsize>) {
        let invocations = Arc::new(AtomicUsize::new(0));
        (
            Self {
                protocol: ProtocolVersion::CURRENT,
                capabilities,
                behavior,
                invocations: Arc::clone(&invocations),
            },
            invocations,
        )
    }

    fn with_protocol(mut self, protocol: ProtocolVersion) -> Self {
        self.protocol = protocol;
        self
    }
}

impl ExtensionBackend for MockExtension {
    fn handshake(
        &mut self,
        request: HandshakeRequest,
    ) -> Result<HandshakeResponse, ExtensionError> {
        Ok(HandshakeResponse {
            protocol: self.protocol,
            capabilities: self.capabilities.intersection(&request.granted),
        })
    }

    fn invoke(&mut self, request: InvokeRequest) -> Result<InvokeOutcome, ExtensionError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        match &self.behavior {
            Behavior::Complete(message) => Ok(InvokeOutcome::Completed {
                message: Some(message.clone()),
            }),
            Behavior::Uppercase => {
                let snapshot = request
                    .document
                    .ok_or_else(|| ExtensionError::InvalidSnapshot {
                        reason: "mock needs a document snapshot".into(),
                    })?;
                let edit = TextEdit::new(
                    TextRange {
                        start: 0,
                        end: snapshot.text.len(),
                    },
                    snapshot.text.to_uppercase(),
                );
                Ok(InvokeOutcome::Edit {
                    proposal: EditProposal::new(&snapshot, edit),
                })
            }
            Behavior::Proposal(proposal) => Ok(InvokeOutcome::Edit {
                proposal: proposal.clone(),
            }),
            Behavior::WithoutSelection => {
                assert!(request.selection.is_none());
                let document = request.document.expect("read command sees the document");
                assert!(
                    document.selection.is_none(),
                    "ungranted selection must be hidden"
                );
                assert_eq!(document.text, "hello");
                Ok(InvokeOutcome::completed())
            }
            Behavior::SelectionOnly(expected) => {
                assert!(request.document.is_none());
                assert_eq!(&request.selection, expected);
                Ok(InvokeOutcome::completed())
            }
            Behavior::Wait(started, release) => {
                let _ = started.send(());
                let _ = release.lock().unwrap().recv();
                Ok(InvokeOutcome::Completed { message: None })
            }
            Behavior::Sleep(duration) => {
                thread::sleep(*duration);
                Ok(InvokeOutcome::completed())
            }
            Behavior::Fail(message) => Err(ExtensionError::ExtensionFailure {
                message: message.clone(),
            }),
            Behavior::Panic => panic!("mock extension exploded"),
        }
    }
}

fn edit_descriptor() -> CommandDescriptor {
    CommandDescriptor::new(EDIT_COMMAND, 1, "Uppercase")
        .requiring(caps(&[Capability::DocumentRead, Capability::DocumentEdit]))
        .mutating(true)
}

fn read_descriptor() -> CommandDescriptor {
    CommandDescriptor::new(READ_COMMAND, 1, "Inspect").requiring(caps(&[Capability::DocumentRead]))
}

fn mock_manifest(protocol: ProtocolVersion) -> ExtensionManifest {
    ExtensionManifest::new(EXTENSION_ID, "Mock Extension", "1.0.0", protocol)
        .with_capabilities(caps(&[
            Capability::DocumentRead,
            Capability::DocumentEdit,
            Capability::SelectionRead,
        ]))
        .with_command(read_descriptor())
        .with_command(edit_descriptor())
}

fn full_config() -> ExtensionHostConfig {
    ExtensionHostConfig::new()
        .opt_in(EXTENSION_ID)
        .grant(Capability::DocumentRead)
        .grant(Capability::DocumentEdit)
        .grant(Capability::SelectionRead)
}

fn snapshot(document: u64, revision: u64, text: &str) -> DocumentSnapshot {
    DocumentSnapshot {
        document,
        revision,
        text: text.to_owned(),
        language: Some("json".into()),
        selection: Some(TextRange { start: 0, end: 1 }),
        read_only: false,
    }
}

fn start_mock(
    config: ExtensionHostConfig,
    manifest: ExtensionManifest,
    behavior: Behavior,
) -> (ExtensionHost, Arc<AtomicUsize>) {
    let (backend, calls) = MockExtension::new(
        behavior,
        caps(&[
            Capability::DocumentRead,
            Capability::DocumentEdit,
            Capability::SelectionRead,
        ]),
    );
    let host = ExtensionHost::start(config, manifest, Box::new(backend)).expect("host starts");
    (host, calls)
}

#[test]
fn t097_host_accepts_compatible_mock_extension() {
    let (mut host, calls) = start_mock(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Uppercase,
    );
    assert_eq!(host.manifest().id, EXTENSION_ID);
    assert!(host
        .granted_capabilities()
        .contains(Capability::DocumentRead));
    assert!(host
        .granted_capabilities()
        .contains(Capability::DocumentEdit));

    let current = snapshot(7, 1, "hello");
    let outcome = host
        .invoke(
            VersionedCommand::new(EDIT_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new(),
        )
        .expect("compatible command runs");
    let proposal = match outcome {
        InvokeOutcome::Edit { proposal } => proposal,
        other => panic!("expected edit, got {other:?}"),
    };
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let committed = host
        .commit_edit(EDIT_COMMAND, &current, &proposal)
        .expect("fresh revision commits");
    assert_eq!(committed.document, 7);
    assert_eq!(committed.revision, 2);
    assert_eq!(committed.text, "HELLO");
    // The original snapshot is immutable.
    assert_eq!(current.text, "hello");

    host.shutdown().expect("shutdown succeeds");
}

#[test]
fn t097_extensions_are_opt_in_and_defaults_stay_intrinsic() {
    // Default configuration accepts no extension.
    let default = ExtensionHostConfig::default();
    assert!(!default.is_enabled(EXTENSION_ID));
    assert!(default.granted_capabilities().is_empty());
    assert_eq!(default.enabled_extensions().count(), 0);

    let (backend, _) = MockExtension::new(
        Behavior::Complete("ok".into()),
        caps(&[Capability::DocumentRead]),
    );
    let error = ExtensionHost::start(
        ExtensionHostConfig::new(),
        mock_manifest(ProtocolVersion::CURRENT),
        Box::new(backend),
    )
    .err()
    .expect("disabled extension must be rejected");
    assert!(matches!(error, ExtensionError::NotEnabled { .. }));
    assert_eq!(error.code(), "not_enabled");
    assert!(error.to_string().contains("opt in explicitly"));

    // Every default RustPad function is intrinsic and remains present without
    // any extension loaded.
    assert!(builtin_features().len() >= 30);
    for expected in [
        "file.open",
        "file.save",
        "edit.undo",
        "edit.find",
        "format.json",
        "format.xml",
        "tools.sql",
        "tools.diff",
        "preferences.settings",
        "preferences.shortcuts",
        "preferences.toolbar",
        "macros.replay",
        "commands.user",
        "session.recovery",
    ] {
        assert!(
            builtin_feature(expected).is_some(),
            "missing intrinsic feature {expected}"
        );
    }
    assert!(is_builtin_feature("format.json"));
    assert!(is_reserved_command_name("format"));
    assert!(is_reserved_command_name("rustpad.format"));
}

#[test]
fn t097_host_rejects_mismatched_protocol_versions() {
    // Direct compatibility matrix.
    let host_newer_minor = ProtocolVersion::new(1, 4);
    assert!(ProtocolVersion::new(1, 0).is_compatible_with(host_newer_minor));
    assert!(ProtocolVersion::new(1, 4).is_compatible_with(host_newer_minor));
    assert!(!ProtocolVersion::new(1, 5).is_compatible_with(host_newer_minor));
    assert!(!ProtocolVersion::new(2, 0).is_compatible_with(host_newer_minor));
    assert_eq!(
        ProtocolVersion::CURRENT,
        ProtocolVersion::new(API_MAJOR, API_MINOR)
    );

    // Major mismatch from the manifest.
    let (backend, calls) = MockExtension::new(
        Behavior::Complete("unused".into()),
        caps(&[Capability::DocumentRead]),
    );
    let major_error = ExtensionHost::start(
        full_config(),
        mock_manifest(ProtocolVersion::new(2, 0)),
        Box::new(backend),
    )
    .err()
    .expect("major mismatch must be rejected");
    assert!(matches!(
        major_error,
        ExtensionError::ProtocolMismatch { .. }
    ));
    assert_eq!(major_error.code(), "protocol_mismatch");
    let message = major_error.to_string();
    assert!(message.contains("2.0"), "{message}");
    assert!(message.contains("1.0"), "{message}");
    assert!(message.contains("major"), "{message}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Extension requiring a newer minor than the host implements.
    let (backend, _) = MockExtension::new(
        Behavior::Complete("unused".into()),
        caps(&[Capability::DocumentRead]),
    );
    let minor_error = ExtensionHost::start(
        full_config(),
        mock_manifest(ProtocolVersion::new(API_MAJOR, API_MINOR + 1)),
        Box::new(backend),
    )
    .err()
    .expect("newer minor must be rejected");
    assert!(minor_error.to_string().contains("minor"));
    assert!(minor_error.to_string().contains("1.1"));
    assert!(minor_error.to_string().contains("1.0"));

    // A backend that lies during handshake is rejected.
    let (backend, _) = MockExtension::new(
        Behavior::Complete("unused".into()),
        caps(&[Capability::DocumentRead]),
    );
    let backend = backend.with_protocol(ProtocolVersion::new(2, 0));
    let reply_error = ExtensionHost::start(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Box::new(backend),
    )
    .err()
    .expect("mismatched handshake reply must be rejected");
    assert!(matches!(
        reply_error,
        ExtensionError::ProtocolMismatch { .. }
    ));
    assert!(reply_error.to_string().contains("handshake replied"));
}

#[test]
fn t097_command_versions_and_names_are_checked() {
    let (mut host, calls) = start_mock(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Complete("ok".into()),
    );
    let current = snapshot(1, 1, "abc");

    let mismatch = host
        .invoke(
            VersionedCommand::new(EDIT_COMMAND, 2),
            Some(&current),
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("command version mismatch must be rejected");
    assert_eq!(
        mismatch,
        ExtensionError::CommandVersionMismatch {
            command: EDIT_COMMAND.into(),
            requested: 2,
            available: 1,
        }
    );
    assert_eq!(mismatch.code(), "command_version_mismatch");
    assert!(mismatch.to_string().contains("version 2"));
    assert!(mismatch.to_string().contains("version 1"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let unknown = host
        .invoke(
            VersionedCommand::new("mock.missing", 1),
            Some(&current),
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("unknown command must be rejected");
    assert_eq!(
        unknown,
        ExtensionError::UnknownCommand {
            command: "mock.missing".into()
        }
    );
    assert!(unknown.to_string().contains("mock.missing"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Command descriptors must use a positive version and non-reserved names.
    let mut manifest = mock_manifest(ProtocolVersion::CURRENT);
    manifest.commands[0].version = 0;
    assert!(manifest.validate().is_err());
    let mut shadow = mock_manifest(ProtocolVersion::CURRENT);
    shadow.commands[0].name = "format".into();
    let shadow_error = shadow.validate().expect_err("built-ins are unshadowable");
    assert!(shadow_error.to_string().contains("built-in"));
}

#[test]
fn t097_capability_declarations_are_enforced() {
    // Manifest declaring a command whose capability is not declared is invalid.
    let mut undeclared =
        ExtensionManifest::new(EXTENSION_ID, "Mock", "1.0.0", ProtocolVersion::CURRENT)
            .with_capabilities(caps(&[Capability::DocumentRead]))
            .with_command(edit_descriptor());
    let manifest_error = undeclared
        .validate()
        .expect_err("undeclared capability rejected");
    assert!(matches!(
        manifest_error,
        ExtensionError::InvalidManifest { .. }
    ));
    assert!(manifest_error.to_string().contains("document.edit"));

    // A mutating command must require both read and edit capabilities.
    undeclared.capabilities = caps(&[Capability::DocumentRead, Capability::DocumentEdit]);
    undeclared.commands[0].requires = caps(&[Capability::DocumentEdit]);
    let mutate_error = undeclared
        .validate()
        .expect_err("missing read requirement rejected");
    assert!(mutate_error.to_string().contains("document.read"));

    // Host grants only read; the mutating command is denied before dispatch.
    let config = ExtensionHostConfig::new()
        .opt_in(EXTENSION_ID)
        .grant(Capability::DocumentRead);
    let (mut host, calls) = start_mock(
        config,
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::WithoutSelection,
    );
    assert!(host
        .granted_capabilities()
        .contains(Capability::DocumentRead));
    assert!(!host
        .granted_capabilities()
        .contains(Capability::DocumentEdit));

    let current = snapshot(3, 4, "hello").with_selection(TextRange { start: 0, end: 3 });
    let denied = host
        .invoke(
            VersionedCommand::new(EDIT_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("edit capability was not granted");
    assert_eq!(
        denied,
        ExtensionError::CapabilityDenied {
            command: EDIT_COMMAND.into(),
            capability: Capability::DocumentEdit,
        }
    );
    assert_eq!(denied.code(), "capability_denied");
    let message = denied.to_string();
    assert!(message.contains("`document.edit`"), "{message}");
    assert!(message.contains(EDIT_COMMAND), "{message}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "denied command never runs");

    // Read-only command still works and receives no selection without grant.
    let outcome = host
        .invoke(
            VersionedCommand::new(READ_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new(),
        )
        .expect("read command is allowed");
    assert_eq!(outcome, InvokeOutcome::completed());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Capability sets serialize as stable identifiers and reject unknown ones.
    let declared = caps(&[Capability::DocumentRead, Capability::SelectionRead]);
    let encoded = serde_json::to_value(&declared).unwrap();
    assert_eq!(encoded, json!(["document.read", "selection.read"]));
    let decoded: CapabilitySet = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, declared);
    let bad = r#"{"id":"mock.extension","name":"Mock","version":"1.0.0","protocol":{"major":1,"minor":0},"capabilities":["document.telepathy"]}"#;
    assert!(serde_json::from_str::<ExtensionManifest>(bad).is_err());
}

#[test]
fn selection_only_commands_get_the_range_without_document_content() {
    let required = caps(&[Capability::SelectionRead]);
    let command = VersionedCommand::new(READ_COMMAND, 1);
    let manifest = ExtensionManifest::new(EXTENSION_ID, "Mock", "1.0.0", ProtocolVersion::CURRENT)
        .with_capabilities(required.clone())
        .with_command(
            CommandDescriptor::new(READ_COMMAND, 1, "Inspect selection").requiring(required),
        );
    let config = ExtensionHostConfig::new()
        .opt_in(EXTENSION_ID)
        .grant(Capability::SelectionRead);
    let current = snapshot(7, 3, "hello");
    let (mut host, calls) = start_mock(
        config.clone(),
        manifest.clone(),
        Behavior::SelectionOnly(current.selection),
    );
    assert!(matches!(
        host.invoke(command.clone(), None, json!({}), InvokeOptions::new()),
        Err(ExtensionError::InvalidSnapshot { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        host.invoke(
            command.clone(),
            Some(&current),
            json!({}),
            InvokeOptions::new()
        ),
        Ok(InvokeOutcome::completed())
    );
    let (mut host, _) = start_mock(config, manifest, Behavior::SelectionOnly(None));
    let current = DocumentSnapshot {
        selection: None,
        ..current
    };
    assert_eq!(
        host.invoke(command, Some(&current), json!({}), InvokeOptions::new()),
        Ok(InvokeOutcome::completed())
    );
}

#[test]
fn t097_stale_document_edits_are_rejected_with_diagnostic() {
    let (mut host, _) = start_mock(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Uppercase,
    );
    let old = snapshot(7, 3, "hello");
    let outcome = host
        .invoke(
            VersionedCommand::new(EDIT_COMMAND, 1),
            Some(&old),
            json!({}),
            InvokeOptions::new(),
        )
        .expect("edit proposed");
    let proposal = match outcome {
        InvokeOutcome::Edit { proposal } => proposal,
        other => panic!("expected edit, got {other:?}"),
    };
    assert_eq!(proposal.base, DocumentVersion::from_parts(7, 3));

    // The user edits the document while the extension is returning.
    let newer = snapshot(7, 4, "hello world");
    let stale = host
        .commit_edit(EDIT_COMMAND, &newer, &proposal)
        .expect_err("stale revision must be rejected");
    assert_eq!(
        stale,
        ExtensionError::StaleDocument {
            document: 7,
            expected_revision: 3,
            current_revision: 4,
        }
    );
    assert_eq!(stale.code(), "stale_document");
    let message = stale.to_string();
    assert!(message.contains("stale document edit"), "{message}");
    assert!(message.contains("revision 3"), "{message}");
    assert!(message.contains("current revision is 4"), "{message}");
    assert!(message.contains("discarded"), "{message}");
    assert_eq!(
        newer.text, "hello world",
        "stale edit leaves text untouched"
    );

    // Wrong document identity is distinct from a stale revision.
    let other_document = snapshot(8, 3, "hello");
    let wrong = host
        .commit_edit(EDIT_COMMAND, &other_document, &proposal)
        .expect_err("wrong document must be rejected");
    assert_eq!(
        wrong,
        ExtensionError::WrongDocument {
            expected: 7,
            current: 8,
        }
    );
    assert!(wrong.to_string().contains("document 7"));
    assert!(wrong.to_string().contains("document 8"));

    // Read-only documents and large-file viewer placeholders refuse edits.
    let read_only = snapshot(7, 3, "hello").with_read_only(true);
    let read_only_error = host
        .commit_edit(EDIT_COMMAND, &read_only, &proposal)
        .expect_err("read-only document must refuse edits");
    assert_eq!(
        read_only_error,
        ExtensionError::ReadOnlyDocument { document: 7 }
    );
    assert!(read_only_error.to_string().contains("read-only"));

    // Out-of-bounds and UTF-8-splitting edits are diagnosed, not applied.
    let invalid = EditProposal::new(&old, TextEdit::new(TextRange { start: 0, end: 999 }, "x"));
    let invalid_error = host
        .commit_edit(EDIT_COMMAND, &old, &invalid)
        .expect_err("invalid range must be rejected");
    assert!(matches!(invalid_error, ExtensionError::InvalidEdit { .. }));
    assert!(invalid_error.to_string().contains("999"));

    let split_utf8 = EditProposal::new(
        &snapshot(7, 3, "é"),
        TextEdit::new(TextRange { start: 0, end: 1 }, "x"),
    );
    assert!(matches!(
        split_utf8.edit.apply_to("é"),
        Err(ExtensionError::InvalidEdit { .. })
    ));

    // An extension lying about its base revision is rejected during invoke.
    let forged = EditProposal {
        base: DocumentVersion::from_parts(7, 1),
        edit: TextEdit::new(TextRange { start: 0, end: 0 }, "x"),
    };
    let (mut forging_host, _) = start_mock(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Proposal(forged.clone()),
    );
    let invocation_error = forging_host
        .invoke(
            VersionedCommand::new(EDIT_COMMAND, 1),
            Some(&old),
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("stale extension response must be rejected");
    assert!(matches!(
        invocation_error,
        ExtensionError::StaleDocument { .. }
    ));
    let forged_error = forging_host
        .commit_edit(EDIT_COMMAND, &old, &forged)
        .expect_err("forged base revision must be stale");
    assert_eq!(forged_error, invocation_error);
}

#[test]
fn t097_timeouts_failures_cancellation_and_output_bounds() {
    // Invalid timeout construction and host ceiling checks.
    assert!(matches!(
        Timeout::from_millis(0),
        Err(ExtensionError::InvalidTimeout { .. })
    ));
    assert!(matches!(
        Timeout::from_millis(Timeout::MAX_MILLIS + 1),
        Err(ExtensionError::InvalidTimeout { .. })
    ));
    let short_timeout = Timeout::from_millis(25).unwrap();

    // Slow extension returns Timeout instead of blocking the caller.
    let config = full_config().with_default_timeout(Timeout::from_millis(1_000).unwrap());
    let (mut host, _) = start_mock(
        config,
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Sleep(Duration::from_millis(400)),
    );
    let current = snapshot(1, 1, "abc");
    let started = Instant::now();
    let timeout_error = host
        .invoke(
            VersionedCommand::new(READ_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new().with_timeout(short_timeout),
        )
        .expect_err("slow response must time out");
    assert_eq!(
        timeout_error,
        ExtensionError::Timeout {
            command: READ_COMMAND.into(),
            timeout_ms: 25,
        }
    );
    assert_eq!(timeout_error.code(), "timeout");
    assert!(timeout_error.to_string().contains("timed out after 25 ms"));
    assert!(timeout_error.to_string().contains("discarded"));
    assert!(
        started.elapsed() < Duration::from_millis(350),
        "host waited too long: {:?}",
        started.elapsed()
    );

    // Request timeout above the host maximum is refused before dispatch.
    let max_timeout = Timeout::from_millis(100).unwrap();
    let capped = full_config()
        .with_default_timeout(max_timeout)
        .with_max_timeout(max_timeout);
    let (mut capped_host, capped_calls) = start_mock(
        capped,
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Complete("ok".into()),
    );
    let over_limit = capped_host
        .invoke(
            VersionedCommand::new(READ_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new().with_timeout(Timeout::from_millis(101).unwrap()),
        )
        .expect_err("over-limit timeout must be rejected");
    assert!(matches!(
        over_limit,
        ExtensionError::InvalidTimeout {
            timeout_ms: 101,
            ..
        }
    ));
    assert_eq!(capped_calls.load(Ordering::SeqCst), 0);

    // Pre-cancelled and in-flight cancellation both stop waiting promptly.
    let flag = CancelFlag::new();
    assert!(!flag.is_cancelled());
    flag.cancel();
    assert!(flag.is_cancelled());
    let (mut host, _) = start_mock(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Sleep(Duration::from_millis(400)),
    );
    let cancelled = host
        .invoke(
            VersionedCommand::new(READ_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new()
                .with_timeout(Timeout::from_millis(1_000).unwrap())
                .with_cancellation(flag),
        )
        .expect_err("cancelled request must stop");
    assert_eq!(
        cancelled,
        ExtensionError::Cancelled {
            command: READ_COMMAND.into()
        }
    );
    assert_eq!(cancelled.code(), "cancelled");

    let live_cancel = CancelFlag::new();
    let cancel_from_ui = live_cancel.clone();
    let cancel_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        cancel_from_ui.cancel();
    });
    let started = Instant::now();
    let live_error = host
        .invoke(
            VersionedCommand::new(READ_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new()
                .with_timeout(Timeout::from_millis(1_000).unwrap())
                .with_cancellation(live_cancel),
        )
        .expect_err("cancelled while running must stop");
    cancel_thread.join().unwrap();
    assert!(matches!(live_error, ExtensionError::Cancelled { .. }));
    assert!(started.elapsed() < Duration::from_millis(300));

    // Extension failures and panics are surfaced with clear diagnostics.
    let (mut failing, _) = start_mock(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Fail("backend refused request".into()),
    );
    let failure = failing
        .invoke(
            VersionedCommand::new(READ_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("failure must surface");
    assert!(matches!(failure, ExtensionError::ExtensionFailure { .. }));
    assert!(failure.to_string().contains("backend refused request"));
    drop(failing);

    let (mut panicking, _) = start_mock(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Panic,
    );
    let panic_error = panicking
        .invoke(
            VersionedCommand::new(READ_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("panic must surface as an error");
    assert!(matches!(panic_error, ExtensionError::Panicked { .. }));
    assert!(panic_error.to_string().contains("mock extension exploded"));
    drop(panicking);

    // Output is bounded.
    let (mut verbose, _) = start_mock(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Complete("x".repeat(MAX_OUTPUT_BYTES + 1)),
    );
    let oversized = verbose
        .invoke(
            VersionedCommand::new(READ_COMMAND, 1),
            Some(&current),
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("oversized output must be rejected");
    assert!(matches!(oversized, ExtensionError::InvalidResponse { .. }));
    assert!(oversized.to_string().contains("65536 byte limit"));
}

#[test]
fn t097_timed_out_backend_does_not_queue_more_work() {
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (mut host, invocations) = start_mock(
        full_config(),
        mock_manifest(ProtocolVersion::CURRENT),
        Behavior::Wait(started_tx, Arc::new(Mutex::new(release_rx))),
    );
    let snapshot = snapshot(1, 1, "abc");
    let timeout = Timeout::from_millis(150).unwrap();
    let mut invoke = || {
        host.invoke(
            VersionedCommand::new(READ_COMMAND, 1),
            Some(&snapshot),
            json!({}),
            InvokeOptions::new().with_timeout(timeout),
        )
    };
    assert!(matches!(invoke(), Err(ExtensionError::Timeout { .. })));
    started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let busy = invoke().unwrap_err();
    assert!(matches!(busy, ExtensionError::ExtensionFailure { .. }));
    assert!(busy.to_string().contains("still busy"));
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    release_tx.send(()).unwrap();
}

#[test]
fn t097_protocol_messages_round_trip_and_forward_compatible() {
    let request = InvokeRequest {
        id: RequestId(9),
        command: VersionedCommand::new(EDIT_COMMAND, 1),
        timeout_ms: 750,
        document: Some(snapshot(7, 2, "hello").with_read_only(false)),
        selection: None,
        arguments: json!({"mode": "full", "count": 2}),
    };
    let host_message = HostMessage::Invoke {
        request: request.clone(),
    };
    let json = serde_json::to_string(&host_message).unwrap();
    assert!(json.contains("\"type\":\"invoke\""));
    assert_eq!(
        serde_json::from_str::<HostMessage>(&json).unwrap(),
        host_message
    );

    let response = ExtensionMessage::Result {
        id: RequestId(9),
        outcome: InvokeOutcome::completed_with("done"),
    };
    let json = serde_json::to_string(&response).unwrap();
    assert!(json.contains("\"type\":\"result\""));
    assert_eq!(
        serde_json::from_str::<ExtensionMessage>(&json).unwrap(),
        response
    );

    let error = ExtensionError::StaleDocument {
        document: 7,
        expected_revision: 2,
        current_revision: 3,
    };
    let failed = ExtensionMessage::Failed {
        id: RequestId(9),
        error: error.clone(),
    };
    let json = serde_json::to_string(&failed).unwrap();
    assert!(json.contains("\"code\":\"stale_document\""));
    assert_eq!(
        serde_json::from_str::<ExtensionMessage>(&json).unwrap(),
        failed
    );

    // Unknown fields in the same major version are ignored for additive minors.
    let manifest_json = r#"{
        "id": "mock.extension",
        "name": "Mock Extension",
        "version": "1.0.0",
        "protocol": {"major": 1, "minor": 0},
        "capabilities": ["document.read"],
        "commands": [{
            "name": "mock.inspect",
            "version": 1,
            "title": "Inspect",
            "requires": ["document.read"],
            "optional_future_flag": true
        }],
        "optional_future_section": {"key": "value"}
    }"#;
    let parsed: ExtensionManifest = serde_json::from_str(manifest_json).unwrap();
    assert_eq!(parsed.id, EXTENSION_ID);
    assert_eq!(parsed.commands.len(), 1);
    parsed.validate().unwrap();
    assert_eq!(HostMessage::Shutdown.kind(), "shutdown");
}
