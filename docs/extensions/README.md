# RustPad extension interface (T097)

RustPad v1.0 ships every default function intrinsically: file and session
handling, editing, search/replace, formatting, developer tools, themes,
preferences, shortcuts, toolbar, macros and configured user commands all work
without any extension installed or enabled.

Extensions are an optional, opt-in layer on top of that built-in editor. The
interface is defined by `rustpad_extensions::api` in
`crates/extensions/src/api/` and is deliberately small, versioned and
capability-gated. The default `ExtensionHostConfig` enables no extensions and
grants no capabilities.

## 1. Opt-in lifecycle

1. The application reads the user's explicit opt-in list. An extension manifest
   that is not listed by id fails with `ExtensionError::NotEnabled`
   (`not_enabled`), whose diagnostic tells the user to opt in explicitly.
2. The user grants capabilities explicitly (`document.read`, `document.edit`,
   `selection.read`, `workspace.read`). Declaration in a manifest is a request,
   never a grant. The host computes
   `granted = user grants ∩ manifest declarations` and sends that set in the
   handshake. The extension acknowledges a subset; a handshake claiming an
   ungranted capability is rejected with `InvalidResponse`.
3. The host checks protocol compatibility and dispatches commands. Every
   command carries a name and an exact positive command schema version.
4. The host may shut down the extension cleanly; disabling or crashing the
   extension never changes the availability of built-in RustPad functions.

## 2. Protocol versions and compatibility rules

`ProtocolVersion { major, minor }` identifies the messaging interface.
`API_MAJOR = 1`, `API_MINOR = 0` (`ProtocolVersion::CURRENT = 1.0`).

An extension written for version `E` is accepted by host version `H` when:

| Rule | Result |
| --- | --- |
| `E.major == H.major` | Required. Any major difference is rejected with `ProtocolMismatch`. |
| `E.minor <= H.minor` | Required. An extension requiring a newer minor is rejected with `ProtocolMismatch`. |
| `E.minor < H.minor` | Accepted. Newer hosts accept older extensions in the same major version. |
| `E.minor == H.minor` | Accepted. |
| Handshake reply differs from the manifest version | Rejected with `ProtocolMismatch`. |
| Unknown JSON fields in a manifest/message | Ignored, so additive minor revisions are forward-compatible. |
| Unknown capability identifier | Rejected during deserialization, never silently ignored. |

Major versions only change for incompatible semantics or wire shapes. Minor
versions may add optional fields, new capabilities and new commands; existing
commands must keep their declared version semantics. The compatibility check is
implemented by `ProtocolVersion::ensure_compatible`.

Command versions are independent of protocol versions. `VersionedCommand` is
`{ name, version }`; the manifest declares each command once with a positive
version. Invoking an undeclared command returns `UnknownCommand`; invoking a
declared command with another version returns `CommandVersionMismatch` with the
requested and available versions. Both errors occur before any extension code
runs. Command names are lowercase ASCII (`[a-z0-9._-]`, 1–128 characters),
unique within a manifest, and must not use the reserved `rustpad.` namespace or
shadow a built-in feature/command (`format`, `minify`, `validate`, `save`,
`undo`, `find`, `replace`, `preferences`, `macro`, `user-command`, etc.).

## 3. Capabilities

| Capability id | Meaning | Enforcement |
| --- | --- | --- |
| `document.read` | Receive `DocumentSnapshot` values (text, language, revision). | Command requiring it is denied if ungranted; without it no snapshot is attached to requests. |
| `document.edit` | Return `EditProposal` values the host may commit. | Denied before dispatch if a command requires it; also checked before accepting an edit response and again at commit. |
| `selection.read` | Receive the active selection byte range. | The range is omitted without a grant. A command requiring it is denied. |
| `workspace.read` | Read bounded, explicitly exposed workspace metadata. | Reserved for workspace-aware commands; checked the same way. |

Every command descriptor has a `requires` set. A manifest must declare every
capability any of its commands require, otherwise `ExtensionManifest::validate`
returns `InvalidManifest`. A mutating command (`mutates_document: true`) must
require both `document.read` and `document.edit`. A command declared read-only
that returns an edit is rejected with `InvalidResponse`.

Denial diagnostics include the command and capability, for example:

> extension command `mock.uppercase` is not allowed: the host did not grant
> capability `document.edit` (propose edits to the active document)

## 4. Document snapshots and edits

`DocumentSnapshot` is an immutable, serializable view:

```json
{
  "document": 7,
  "revision": 3,
  "text": "hello",
  "language": "json",
  "selection": {"start": 0, "end": 1},
  "read_only": false
}
```

* Offsets are zero-based, half-open UTF-8 **byte** ranges, matching
  `rustpad-contracts`. A range must lie within the text and on UTF-8 scalar
  boundaries; otherwise it is rejected as `InvalidSnapshot` or `InvalidEdit`.
* `document` is the stable `DocumentId` and `revision` is the `Revision` from
  `rustpad-contracts`. They cross the wire as `u64` and convert through
  `DocumentVersion` / the live editor `Version`.
* Snapshots are bounded to the active document the command declares it needs.
  Read-only large-file viewer placeholders and read-only documents carry
  `read_only: true`; proposed edits are rejected with `ReadOnlyDocument` and
  the viewer's placeholder is never opened for editing.

An edit is `EditProposal { base: DocumentVersion, edit: TextEdit }`, where
`TextEdit { range: TextRange, replacement: String }`. The extension must copy
`base` from the snapshot it received. The host verifies the base **twice**:

1. Immediately after the invocation, the proposal must match the snapshot that
   was sent; otherwise the response is rejected.
2. Immediately before applying, `commit_edit` checks the live document
   snapshot again. A changed revision returns `StaleDocument` with document id,
   expected revision and current revision; a different document id returns
   `WrongDocument`. The edit is discarded and the text is untouched.

A stale diagnostic reads:

> stale document edit for document 7: extension edits revision 3, but the
> current revision is 4; the edit was discarded

The real editor must apply an accepted edit through its `replace(expected
version, edit)` path as one undo unit, so Undo reverses an extension edit
exactly like a built-in edit. Extension failures, timeouts and cancellation
never leave partial edits, because only the complete validated proposal is
committed.

## 5. Commands and manifests

`ExtensionManifest`:

```json
{
  "id": "mock.extension",
  "name": "Mock Extension",
  "version": "1.0.0",
  "protocol": {"major": 1, "minor": 0},
  "description": "Example",
  "capabilities": ["document.read", "document.edit"],
  "commands": [
    {
      "name": "mock.uppercase",
      "version": 1,
      "title": "Uppercase",
      "description": "Uppercase the active document",
      "requires": ["document.read", "document.edit"],
      "mutates_document": true
    }
  ]
}
```

`ExtensionManifest::validate` rejects:

* malformed extension/command identifiers,
* empty display names, versions or command titles,
* zero command versions,
* duplicate command names,
* commands that shadow a built-in function or use `rustpad.`,
* commands requiring capabilities the manifest did not declare,
* mutating commands that do not require both `document.read` and
  `document.edit`.

## 6. Messaging

The wire format is JSON messages tagged by `type` (serde internally tagged
enums `HostMessage` and `ExtensionMessage`). Host to extension:

```json
{"type":"handshake","handshake":{"protocol":{"major":1,"minor":0},"extension_id":"mock.extension","granted":["document.read"]}}
{"type":"invoke","request":{"id":1,"command":{"name":"mock.uppercase","version":1},"timeout_ms":2000,"document":{...},"arguments":{}}}
{"type":"cancel","id":1}
{"type":"shutdown"}
```

Extension to host:

```json
{"type":"ready","handshake":{"protocol":{"major":1,"minor":0},"capabilities":["document.read"]}}
{"type":"result","id":1,"outcome":{"kind":"completed","message":"done"}}
{"type":"result","id":1,"outcome":{"kind":"edit","proposal":{"base":{"document":7,"revision":3},"edit":{"range":{"start":0,"end":5},"replacement":"HELLO"}}}}
{"type":"failed","id":1,"error":{"code":"extension_failure","message":"..."}}
```

`InvokeRequest.document` is present only when `document.read` was granted, and
its `selection` only when `selection.read` was granted. For a selection-only
grant, the range is in the optional top-level `InvokeRequest.selection` field
and no document content is sent. The range is absent when there is no selection.
`arguments` is a
JSON value for command-specific options. A completed output `message` is
bounded to `MAX_OUTPUT_BYTES` (64 KiB); longer responses are rejected with
`InvalidResponse`.

## 7. Timeouts, cancellation and isolation

* `Timeout` accepts 1 ms through 30,000 ms (`Timeout::MAX_MILLIS`). The default
  is 2,000 ms (`DEFAULT_TIMEOUT_MS` / `Timeout::default()`).
* A zero timeout or one above 30,000 ms is rejected with `InvalidTimeout`.
  The host also has a configurable `max_timeout`; a per-invocation timeout
  above that ceiling is rejected before dispatch.
* The host executes handshake, invocation and shutdown on a worker thread and
  waits with a 5 ms polling slice so the GTK thread stays responsive.
* On timeout, the late response is dropped and the caller receives `Timeout`
  naming the command and millisecond budget. On `CancelFlag` cancellation the
  caller receives `Cancelled`; cancelled and timed-out responses can never edit
  a document.
* Backend errors surface as `ExtensionFailure`; panics are caught and returned
  as `Panicked` with the panic message. A worker that disconnects without a
  response also produces `ExtensionFailure`.
* The process transport used by the real shell should terminate an extension
  process on timeout/cancel and keep its I/O off the GTK thread; the test host
  in `api::host` enforces the same policy around in-process mock backends.

## 8. Errors and diagnostics

`ExtensionError` is serializable with a stable `code` tag and a human-readable
`Display` diagnostic:

| Code | Cause |
| --- | --- |
| `not_enabled` | Extension was not explicitly opted in. |
| `protocol_mismatch` | Major mismatch, extension minor newer than host, or handshake mismatch. |
| `invalid_manifest` | Structural/command/capability declaration violation. |
| `unknown_command` | Command name not declared by the extension. |
| `command_version_mismatch` | Invocation version differs from the declared version. |
| `capability_denied` | Required capability was not granted. |
| `wrong_document` | Proposal belongs to a different document id. |
| `stale_document` | Revision changed since the snapshot; edit discarded. |
| `invalid_snapshot` | Missing required snapshot or invalid selection range. |
| `invalid_edit` | Edit range outside text or inside a UTF-8 scalar. |
| `read_only_document` | Edit targeted a read-only document or viewer placeholder. |
| `invalid_timeout` | Zero or over-ceiling timeout. |
| `timeout` | Bounded runtime expired; late response discarded. |
| `cancelled` | Request was cancelled by the user/shell. |
| `extension_failure` | Extension reported an error or died. |
| `panicked` | Extension panicked while handling a request. |
| `invalid_response` | Read-only command returned an edit, ungranted capability claimed, output too large, etc. |

## 9. Built-in boundary

`BUILTIN_FEATURES` in `api::builtin` enumerates the intrinsic RustPad
functions. Extensions are additive only: they cannot override built-in actions,
shortcuts, toolbar entries, formatting/tools, preferences, macro replay or
configured user-command launch. Disabling the extension host leaves the
default editor and all default functions usable on a fresh profile.

## 10. Tests

Registered unit tests in `crates/extensions/src/api/tests.rs` exercise a real
mock backend through the host enforcement path:

* `t097_host_accepts_compatible_mock_extension`
* `t097_extensions_are_opt_in_and_defaults_stay_intrinsic`
* `t097_host_rejects_mismatched_protocol_versions`
* `t097_command_versions_and_names_are_checked`
* `t097_capability_declarations_are_enforced`
* `t097_stale_document_edits_are_rejected_with_diagnostic`
* `t097_timeouts_failures_cancellation_and_output_bounds`
* `t097_protocol_messages_round_trip_and_forward_compatible`
