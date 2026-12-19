use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::api::{
    builtin, Capability, CapabilitySet, DocumentSnapshot, ExtensionError, InvokeOptions,
    InvokeOutcome, Timeout, VersionedCommand,
};

use super::*;

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("rustpad-t099-{label}-{}-{sequence}", process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temporary directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/extension")
}

fn copy_example(root: &Path) {
    let destination = root.join("example");
    fs::create_dir_all(&destination).expect("create example copy");
    for file in ["manifest.json", "launch.json", "extension.py"] {
        fs::copy(example_dir().join(file), destination.join(file)).expect("copy example file");
    }
}

fn write_extension_dir(
    root: &Path,
    directory_name: &str,
    manifest: Value,
    script: &str,
    launch_extra: Value,
) -> PathBuf {
    let directory = root.join(directory_name);
    fs::create_dir_all(&directory).expect("create extension directory");
    fs::write(
        directory.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .expect("write manifest");
    fs::write(directory.join("extension.py"), script).expect("write script");
    let mut launch = json!({
        "program": "python3",
        "args": ["-u", "extension.py"],
    });
    if let (Some(target), Some(extra)) = (launch.as_object_mut(), launch_extra.as_object()) {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
    fs::write(
        directory.join("launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .expect("write launch config");
    directory
}

fn probe_script() -> &'static str {
    r#"import json
import sys
import time


def send(message):
    sys.stdout.write(json.dumps(message, ensure_ascii=False) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    message = json.loads(line)
    kind = message.get("type")
    if kind == "handshake":
        granted = message.get("handshake", {}).get("granted", [])
        send({"type": "ready", "handshake": {"protocol": {"major": 1, "minor": 0}, "capabilities": granted}})
    elif kind == "invoke":
        request = message.get("request", {})
        request_id = request.get("id")
        command = request.get("command", {})
        name = command.get("name")
        if name == "probe.echo":
            send({"type": "result", "id": request_id, "outcome": {"kind": "completed", "message": "ok"}})
        elif name == "probe.crash":
            sys.exit(7)
        elif name == "probe.sleep":
            time.sleep(10)
        elif name == "probe.upper":
            document = request.get("document") or {}
            text = document.get("text", "")
            encoded = text.encode("utf-8")
            send({"type": "result", "id": request_id, "outcome": {"kind": "edit", "proposal": {"base": {"document": document.get("document"), "revision": document.get("revision")}, "edit": {"range": {"start": 0, "end": len(encoded)}, "replacement": text.upper()}}}})
        else:
            send({"type": "failed", "id": request_id, "error": {"code": "unknown_command", "command": str(name)}})
    elif kind == "shutdown":
        break
"#
}

fn probe_manifest(id: &str, commands: Value, capabilities: Value) -> Value {
    json!({
        "id": id,
        "name": format!("{id} test extension"),
        "version": "1.0.0",
        "protocol": {"major": 1, "minor": 0},
        "description": "Test-only probe extension",
        "capabilities": capabilities,
        "commands": commands,
    })
}

fn assert_all_builtins_available() {
    assert!(builtin::builtin_features().len() >= 30);
    for feature in builtin::builtin_features() {
        assert!(
            builtin::is_builtin_feature(feature.id),
            "missing built-in feature {}",
            feature.id
        );
    }
}

#[test]
fn t099_disabled_and_incompatible_extensions_are_not_loaded() {
    let temp = TempDir::new("disabled");
    let root = temp.path().join("extensions");
    fs::create_dir_all(&root).unwrap();
    let marker = temp.path().join("started.marker");
    let startup_script = r#"import os, pathlib, sys
pathlib.Path(os.environ["RUSTPAD_T099_MARKER"]).write_text("started")
sys.exit(1)
"#;
    let launch_extra = json!({
        "env": {"RUSTPAD_T099_MARKER": marker.to_string_lossy().into_owned()},
    });
    let marker_manifest = probe_manifest(
        "probe.marker",
        json!([{
            "name": "probe.ping",
            "version": 1,
            "title": "Ping",
            "requires": [],
            "mutates_document": false,
        }]),
        json!([]),
    );
    write_extension_dir(
        &root,
        "disabled",
        marker_manifest,
        startup_script,
        launch_extra.clone(),
    );

    let incompatible_manifest = json!({
        "id": "probe.incompatible",
        "name": "Incompatible probe",
        "version": "1.0.0",
        "protocol": {"major": 2, "minor": 0},
        "capabilities": [],
        "commands": [],
    });
    write_extension_dir(
        &root,
        "incompatible",
        incompatible_manifest,
        startup_script,
        launch_extra,
    );

    let mut host = PluginHost::new(
        PluginHostConfig::new()
            .with_extensions_dir(&root)
            .opt_in("probe.incompatible"),
    );

    let disabled = host
        .extension("probe.marker")
        .expect("disabled extension discovered");
    assert!(!disabled.enabled);
    assert!(!disabled.running);
    assert_eq!(disabled.state, ExtensionState::Disabled);
    assert!(
        !marker.exists(),
        "disabled extension process must not be spawned"
    );

    let incompatible = host
        .extension("probe.incompatible")
        .expect("incompatible extension discovered");
    assert!(incompatible.enabled);
    assert!(!incompatible.compatible);
    assert!(!incompatible.running);
    assert_eq!(incompatible.state, ExtensionState::Incompatible);
    assert!(incompatible
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("major"));
    assert!(
        !marker.exists(),
        "incompatible extension process must not be spawned"
    );

    let incompatible_error = host
        .enable("probe.incompatible")
        .expect_err("incompatible extension must be refused");
    assert!(matches!(
        incompatible_error,
        ExtensionError::ProtocolMismatch { .. }
    ));
    assert!(!marker.exists());

    let failing_error = host
        .enable("probe.marker")
        .expect_err("extension that exits during handshake must fail");
    assert!(matches!(
        failing_error,
        ExtensionError::ExtensionFailure { .. } | ExtensionError::Panicked { .. }
    ));
    assert!(
        marker.exists(),
        "enabled extension should have been spawned"
    );
    let failed = host.extension("probe.marker").unwrap();
    assert!(!failed.running);
    assert_eq!(failed.state, ExtensionState::Failed);
    assert!(failed.error.is_some());

    // The host remains usable even after incompatible and failing extensions.
    assert_all_builtins_available();
    assert!(host.enable("missing.extension").is_err());
}

#[test]
fn t099_no_extensions_keeps_builtin_functions_available() {
    let empty = TempDir::new("empty");
    let host = PluginHost::new(PluginHostConfig::new().with_extensions_dir(empty.path()));
    assert!(host.list().is_empty());
    assert!(host.commands().is_empty());
    assert!(host.running_commands().is_empty());
    assert!(host.scan_errors().is_empty());
    assert_all_builtins_available();
}

#[test]
fn t099_example_extension_enable_invoke_disable_restart() {
    let mut host = PluginHost::new(
        PluginHostConfig::new()
            .with_extensions_dir(example_dir())
            .grant(Capability::DocumentRead),
    );

    let initial = host
        .extension(EXAMPLE_EXTENSION_ID)
        .expect("example extension discovered");
    assert!(!initial.enabled);
    assert!(!initial.running);
    assert_eq!(initial.state, ExtensionState::Disabled);
    assert_eq!(initial.commands.len(), 2);
    assert_all_builtins_available();

    host.enable(EXAMPLE_EXTENSION_ID).expect("enable example");
    assert!(host.is_enabled(EXAMPLE_EXTENSION_ID));
    assert!(host.is_running(EXAMPLE_EXTENSION_ID));
    assert_eq!(
        host.extension(EXAMPLE_EXTENSION_ID).unwrap().state,
        ExtensionState::Running
    );
    assert_eq!(host.running_commands().len(), 2);

    let ping = host
        .invoke_command(
            EXAMPLE_EXTENSION_ID,
            "example.ping",
            None,
            json!({}),
            InvokeOptions::new(),
        )
        .expect("ping succeeds");
    match ping {
        InvokeOutcome::Completed {
            message: Some(message),
        } => {
            assert!(message.contains("pong"), "{message}");
        }
        other => panic!("expected pong completion, got {other:?}"),
    }

    let snapshot = DocumentSnapshot {
        document: 1,
        revision: 2,
        text: "one two three".into(),
        language: Some("plain".into()),
        selection: None,
        read_only: false,
    };
    let counted = host
        .invoke_command(
            EXAMPLE_EXTENSION_ID,
            "example.word-count",
            Some(&snapshot),
            json!({}),
            InvokeOptions::new(),
        )
        .expect("word count succeeds");
    match counted {
        InvokeOutcome::Completed {
            message: Some(message),
        } => {
            assert_eq!(message, "3 words");
        }
        other => panic!("expected word count completion, got {other:?}"),
    }
    assert_eq!(host.extension(EXAMPLE_EXTENSION_ID).unwrap().requests, 2);
    assert_eq!(snapshot.text, "one two three", "example is read-only");

    host.disable(EXAMPLE_EXTENSION_ID).expect("disable example");
    assert!(!host.is_enabled(EXAMPLE_EXTENSION_ID));
    assert!(!host.is_running(EXAMPLE_EXTENSION_ID));
    assert_eq!(
        host.extension(EXAMPLE_EXTENSION_ID).unwrap().state,
        ExtensionState::Disabled
    );
    let disabled_error = host
        .invoke_command(
            EXAMPLE_EXTENSION_ID,
            "example.ping",
            None,
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("disabled extension cannot be invoked");
    assert!(matches!(disabled_error, ExtensionError::NotEnabled { .. }));

    host.restart(EXAMPLE_EXTENSION_ID)
        .expect("restart re-enables a fresh process");
    assert!(host.is_enabled(EXAMPLE_EXTENSION_ID));
    assert!(host.is_running(EXAMPLE_EXTENSION_ID));
    assert_eq!(host.extension(EXAMPLE_EXTENSION_ID).unwrap().requests, 0);
    host.invoke_command(
        EXAMPLE_EXTENSION_ID,
        "example.ping",
        None,
        json!({}),
        InvokeOptions::new(),
    )
    .expect("ping works after restart");
    assert_all_builtins_available();
}

#[test]
fn t103_per_extension_grants_are_explicit_and_isolated() {
    let temp = TempDir::new("grants");
    let root = temp.path().join("extensions");
    fs::create_dir_all(&root).unwrap();
    copy_example(&root);
    let manifest = probe_manifest(
        "probe.grant",
        json!([{
            "name": "probe.read",
            "version": 1,
            "title": "Read",
            "requires": ["document.read"],
            "mutates_document": false,
        }]),
        json!(["document.read"]),
    );
    let script = r#"import json
import sys


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    message = json.loads(line)
    kind = message.get("type")
    if kind == "handshake":
        granted = message.get("handshake", {}).get("granted", [])
        send({"type": "ready", "handshake": {"protocol": {"major": 1, "minor": 0}, "capabilities": granted}})
    elif kind == "invoke":
        request = message.get("request", {})
        request_id = request.get("id")
        name = request.get("command", {}).get("name")
        if name == "probe.read":
            send({"type": "result", "id": request_id, "outcome": {"kind": "completed", "message": "read ok"}})
        else:
            send({"type": "failed", "id": request_id, "error": {"code": "unknown_command", "command": str(name)}})
    elif kind == "shutdown":
        break
"#;
    write_extension_dir(&root, "grant", manifest, script, json!({}));

    let mut host = PluginHost::new(PluginHostConfig::new().with_extensions_dir(&root));
    assert!(!host.extension(EXAMPLE_EXTENSION_ID).unwrap().enabled);
    assert!(!host.extension("probe.grant").unwrap().enabled);

    let read_caps: CapabilitySet = [Capability::DocumentRead].into_iter().collect();
    host.enable_with_capabilities(EXAMPLE_EXTENSION_ID, read_caps.clone())
        .expect("example starts with explicit read grant");
    assert!(host
        .extension_grants(EXAMPLE_EXTENSION_ID)
        .unwrap()
        .contains(Capability::DocumentRead));

    // Enabling another extension without grants must not inherit the first
    // extension's document.read grant.
    host.enable_with_capabilities("probe.grant", CapabilitySet::new())
        .expect("probe starts without grants");
    let snapshot = DocumentSnapshot {
        document: 1,
        revision: 1,
        text: "hello".into(),
        language: None,
        selection: None,
        read_only: false,
    };
    let denied = host
        .invoke_command(
            "probe.grant",
            "probe.read",
            Some(&snapshot),
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("ungranted document.read must be denied");
    assert!(matches!(
        denied,
        ExtensionError::CapabilityDenied {
            capability: Capability::DocumentRead,
            ..
        }
    ));
    assert!(host.extension_grants("probe.grant").unwrap().is_empty());

    // Explicitly granting document.read to probe.grant restarts only that
    // extension with the requested capability.
    host.enable_with_capabilities("probe.grant", read_caps)
        .expect("probe restarts with read grant");
    let allowed = host
        .invoke_command(
            "probe.grant",
            "probe.read",
            Some(&snapshot),
            json!({}),
            InvokeOptions::new(),
        )
        .expect("granted command succeeds");
    assert!(matches!(
        allowed,
        InvokeOutcome::Completed {
            message: Some(message)
        } if message == "read ok"
    ));
    assert!(host.is_running(EXAMPLE_EXTENSION_ID));

    // Disabling revokes explicit grants and leaves the healthy extension alone.
    host.disable("probe.grant").unwrap();
    assert!(host.extension_grants("probe.grant").is_none());
    assert!(host.is_running(EXAMPLE_EXTENSION_ID));
    host.disable(EXAMPLE_EXTENSION_ID).unwrap();
}

#[test]
fn t099_failing_extension_does_not_take_down_editor() {
    let temp = TempDir::new("failing");
    let root = temp.path().join("extensions");
    fs::create_dir_all(&root).unwrap();
    copy_example(&root);
    let manifest = probe_manifest(
        "probe.process",
        json!([
            {
                "name": "probe.echo",
                "version": 1,
                "title": "Echo",
                "requires": [],
                "mutates_document": false,
            },
            {
                "name": "probe.crash",
                "version": 1,
                "title": "Crash",
                "requires": [],
                "mutates_document": false,
            },
            {
                "name": "probe.sleep",
                "version": 1,
                "title": "Sleep",
                "requires": [],
                "mutates_document": false,
            },
        ]),
        json!([]),
    );
    write_extension_dir(&root, "probe", manifest, probe_script(), json!({}));

    let mut host = PluginHost::new(
        PluginHostConfig::new()
            .with_extensions_dir(&root)
            .opt_in(EXAMPLE_EXTENSION_ID)
            .opt_in("probe.process")
            .grant(Capability::DocumentRead),
    );
    assert!(host.is_running(EXAMPLE_EXTENSION_ID));
    assert!(host.is_running("probe.process"));

    let crash_error = host
        .invoke_command(
            "probe.process",
            "probe.crash",
            None,
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("crashed extension must surface an error");
    assert!(matches!(
        crash_error,
        ExtensionError::ExtensionFailure { .. }
    ));
    let crashed = host.extension("probe.process").unwrap();
    assert!(!crashed.running);
    assert_eq!(crashed.state, ExtensionState::Failed);
    assert!(crashed.error.is_some());

    // The rest of the editor and the healthy example extension keep working.
    assert!(host.is_running(EXAMPLE_EXTENSION_ID));
    host.invoke_command(
        EXAMPLE_EXTENSION_ID,
        "example.ping",
        None,
        json!({}),
        InvokeOptions::new(),
    )
    .expect("healthy extension keeps working");
    assert_all_builtins_available();

    host.restart("probe.process").expect("restart after crash");
    host.invoke_command(
        "probe.process",
        "probe.echo",
        None,
        json!({}),
        InvokeOptions::new(),
    )
    .expect("restarted process responds");

    let short_timeout = Timeout::from_millis(50).unwrap();
    let started = Instant::now();
    let timeout_error = host
        .invoke_command(
            "probe.process",
            "probe.sleep",
            None,
            json!({}),
            InvokeOptions::new().with_timeout(short_timeout),
        )
        .expect_err("slow extension must time out");
    assert!(
        matches!(timeout_error, ExtensionError::Timeout { .. }),
        "unexpected {timeout_error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "host waited too long: {:?}",
        started.elapsed()
    );
    assert!(!host.is_running("probe.process"));
    assert!(host.is_running(EXAMPLE_EXTENSION_ID));
    host.invoke_command(
        EXAMPLE_EXTENSION_ID,
        "example.ping",
        None,
        json!({}),
        InvokeOptions::new(),
    )
    .expect("example still responds after another extension times out");

    host.restart("probe.process")
        .expect("restart after timeout");
    host.invoke_command(
        "probe.process",
        "probe.echo",
        None,
        json!({}),
        InvokeOptions::new(),
    )
    .expect("restarted process responds after timeout");
}

#[test]
fn t099_request_budget_and_argument_limits_are_enforced() {
    let mut host = PluginHost::new(
        PluginHostConfig::new()
            .with_extensions_dir(example_dir())
            .with_max_requests(1),
    );
    host.enable(EXAMPLE_EXTENSION_ID).unwrap();
    host.invoke_command(
        EXAMPLE_EXTENSION_ID,
        "example.ping",
        None,
        json!({}),
        InvokeOptions::new(),
    )
    .expect("first request fits budget");

    let limit_error = host
        .invoke_command(
            EXAMPLE_EXTENSION_ID,
            "example.ping",
            None,
            json!({}),
            InvokeOptions::new(),
        )
        .expect_err("second request exceeds budget");
    assert!(matches!(
        limit_error,
        ExtensionError::ExtensionFailure { .. }
    ));
    assert!(limit_error.to_string().contains("limit"));
    assert_eq!(host.extension(EXAMPLE_EXTENSION_ID).unwrap().requests, 1);

    host.restart(EXAMPLE_EXTENSION_ID).unwrap();
    assert_eq!(host.extension(EXAMPLE_EXTENSION_ID).unwrap().requests, 0);
    host.invoke_command(
        EXAMPLE_EXTENSION_ID,
        "example.ping",
        None,
        json!({}),
        InvokeOptions::new(),
    )
    .expect("restart clears request budget");
    host.disable(EXAMPLE_EXTENSION_ID).unwrap();

    let mut limited_arguments = PluginHost::new(
        PluginHostConfig::new()
            .with_extensions_dir(example_dir())
            .with_max_argument_bytes(4),
    );
    limited_arguments.enable(EXAMPLE_EXTENSION_ID).unwrap();
    let argument_error = limited_arguments
        .invoke_command(
            EXAMPLE_EXTENSION_ID,
            "example.ping",
            None,
            json!({"payload": "too large"}),
            InvokeOptions::new(),
        )
        .expect_err("oversized arguments are refused");
    assert!(argument_error.to_string().contains("byte limit"));
    assert!(limited_arguments.is_running(EXAMPLE_EXTENSION_ID));
    limited_arguments
        .invoke_command(
            EXAMPLE_EXTENSION_ID,
            "example.ping",
            None,
            json!({}),
            InvokeOptions::new(),
        )
        .expect("small arguments still work");
}

#[test]
fn t099_edit_proposals_check_revisions_and_read_only() {
    let temp = TempDir::new("edit");
    let root = temp.path().join("extensions");
    fs::create_dir_all(&root).unwrap();
    let manifest = probe_manifest(
        "probe.edit",
        json!([{
            "name": "probe.upper",
            "version": 1,
            "title": "Uppercase",
            "requires": ["document.read", "document.edit"],
            "mutates_document": true,
        }]),
        json!(["document.read", "document.edit"]),
    );
    write_extension_dir(&root, "edit", manifest, probe_script(), json!({}));

    let mut host = PluginHost::new(
        PluginHostConfig::new()
            .with_extensions_dir(&root)
            .opt_in("probe.edit")
            .grant(Capability::DocumentRead)
            .grant(Capability::DocumentEdit),
    );
    host.enable("probe.edit").unwrap();

    let current = DocumentSnapshot {
        document: 7,
        revision: 3,
        text: "hello".into(),
        language: None,
        selection: None,
        read_only: false,
    };
    let outcome = host
        .invoke_command(
            "probe.edit",
            "probe.upper",
            Some(&current),
            json!({}),
            InvokeOptions::new(),
        )
        .expect("edit proposal returned");
    let proposal = match outcome {
        InvokeOutcome::Edit { proposal } => proposal,
        other => panic!("expected edit outcome, got {other:?}"),
    };
    let committed = host
        .commit_edit("probe.edit", "probe.upper", &current, &proposal)
        .expect("fresh revision commits");
    assert_eq!(committed.document, 7);
    assert_eq!(committed.revision, 4);
    assert_eq!(committed.text, "HELLO");
    assert_eq!(current.text, "hello", "snapshot remains immutable");

    let newer = DocumentSnapshot {
        document: 7,
        revision: 4,
        text: "hello world".into(),
        language: None,
        selection: None,
        read_only: false,
    };
    let stale = host
        .commit_edit("probe.edit", "probe.upper", &newer, &proposal)
        .expect_err("stale revision must be rejected");
    assert!(matches!(stale, ExtensionError::StaleDocument { .. }));
    assert_eq!(newer.text, "hello world");

    let read_only = DocumentSnapshot {
        read_only: true,
        ..current.clone()
    };
    let refused = host
        .commit_edit("probe.edit", "probe.upper", &read_only, &proposal)
        .expect_err("read-only document must refuse edits");
    assert!(matches!(
        refused,
        ExtensionError::ReadOnlyDocument { document: 7 }
    ));
}

#[test]
fn t099_shared_host_async_cancel_keeps_caller_free() {
    let temp = TempDir::new("async");
    let root = temp.path().join("extensions");
    fs::create_dir_all(&root).unwrap();
    let manifest = probe_manifest(
        "probe.process",
        json!([
            {
                "name": "probe.echo",
                "version": 1,
                "title": "Echo",
                "requires": [],
                "mutates_document": false,
            },
            {
                "name": "probe.sleep",
                "version": 1,
                "title": "Sleep",
                "requires": [],
                "mutates_document": false,
            },
        ]),
        json!([]),
    );
    write_extension_dir(&root, "probe", manifest, probe_script(), json!({}));

    let shared = SharedPluginHost::from_config(
        PluginHostConfig::new()
            .with_extensions_dir(&root)
            .opt_in("probe.process"),
    );
    shared.enable("probe.process").unwrap();
    let echo = shared.spawn_invoke(
        "probe.process",
        VersionedCommand::new("probe.echo", 1),
        None,
        json!({}),
        Some(Timeout::from_millis(1_000).unwrap()),
    );
    match echo.wait().expect("echo completes") {
        InvokeOutcome::Completed { .. } => {}
        other => panic!("expected completion, got {other:?}"),
    }

    let slow = shared.spawn_invoke(
        "probe.process",
        VersionedCommand::new("probe.sleep", 1),
        None,
        json!({}),
        Some(Timeout::from_millis(5_000).unwrap()),
    );
    // Give the worker time to dispatch the request, then cancel from "UI".
    thread::sleep(Duration::from_millis(80));
    let started = Instant::now();
    slow.cancel();
    let cancelled = slow.wait().expect_err("cancelled request fails promptly");
    assert!(
        matches!(
            cancelled,
            ExtensionError::Cancelled { .. } | ExtensionError::ExtensionFailure { .. }
        ),
        "unexpected {cancelled:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancellation took {:?}",
        started.elapsed()
    );

    shared.restart("probe.process").unwrap();
    shared
        .invoke_command(
            "probe.process",
            "probe.echo",
            None,
            json!({}),
            InvokeOptions::new(),
        )
        .expect("restarted process still works");
    assert_all_builtins_available();
}
