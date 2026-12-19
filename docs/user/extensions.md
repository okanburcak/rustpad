# Optional extension host

RustPad 1.0 ships every default function intrinsically: file and session
handling, editing, search/replace, formatting, developer tools, themes,
preferences, shortcuts, toolbar, macros and configured user commands all work
with no extension installed or enabled.

The extension host is an **optional, opt-in layer** on top of that editor. Its
reference interface lives in `crates/extensions/src/api/`; the full protocol
specification is in [docs/extensions/README.md](../extensions/README.md).

## Enabling and capabilities

- The default `ExtensionHostConfig` enables **no extensions** and grants **no capabilities**. An extension whose id is not explicitly opted in fails with
  `not_enabled`.
- The user grants capabilities explicitly. A manifest's capability list is a
  request, never a grant. The host sends only the intersection of user grants
  and manifest declarations in the handshake; claiming an ungranted capability
  is rejected.
- Available capabilities:

  | Capability | Meaning |
  | --- | --- |
  | `document.read` | Receive an immutable `DocumentSnapshot` (text, language, revision, read-only flag) |
  | `document.edit` | Return an `EditProposal` the host may commit |
  | `selection.read` | Receive the active selection byte range in snapshots |
  | `workspace.read` | Read bounded, explicitly exposed workspace metadata |

- A manifest must declare every capability its commands require; mutating
  commands (`mutates_document: true`) must require both `document.read` and
  `document.edit`. A read-only command that returns an edit is rejected.
- Disabling or crashing an extension never changes the availability of
  built-in RustPad functions, shortcuts, toolbar entries, formatting, tools,
  preferences or macros.

## Protocol and versioning

The messaging interface is protocol `1.0` (`API_MAJOR = 1`, `API_MINOR = 0`).
An extension protocol version `E` is accepted by host version `H` when
`E.major == H.major` and `E.minor <= H.minor`; otherwise it is rejected with
`protocol_mismatch`. Unknown JSON fields are ignored for additive minor
compatibility, while unknown capability identifiers are rejected rather than
silently ignored.

Commands are separately versioned as `{ "name", "version" }`; invoking an
undeclared command returns `unknown_command`, and a version mismatch returns
`command_version_mismatch` before extension code runs. Command names are
lowercase ASCII (`[a-z0-9._-]`, 1–128 chars), unique, must not use reserved
`rustpad.` and must not shadow built-in names such as `format`, `save`,
`preferences`, `macro` or `user-command`.

## Snapshots, edits and revision checks

`DocumentSnapshot` contains document id, revision, text, language, optional
selection and `read_only`. Commands with only `selection.read` receive the
range separately from the document, without the selected text. Offsets are
zero-based half-open UTF-8 byte ranges
on scalar boundaries. Snapshots are bounded to the active document the command
requires; read-only documents and large-file viewer placeholders carry
`read_only: true`, and edits targeting them return `read_only_document`.

An edit proposal carries the snapshot's `base` document id and revision. The
host checks it twice: immediately after invocation it must match the sent
snapshot, and immediately before commit the live document is checked again. A
changed revision returns `stale_document` (discarding the edit); a different
document returns `wrong_document`. Accepted edits are committed through the
editor's revision-checked replace path as one Undo unit.

## Timeouts, failures and isolation

- Request timeouts range from 1 ms to 30,000 ms; the default is 2,000 ms. Zero
  or over-ceiling timeouts are rejected.
- Handshake, invocation and shutdown run on a worker thread and are polled in
  short slices so the GTK thread stays responsive. Slow or failed extension
  responses stay off the GTK thread.
- Timeouts discard late responses; cancellation returns `cancelled`. Panics
  are caught and returned as `panicked`; backend failures are
  `extension_failure`. Output messages are bounded to 64 KiB.
- Cancelled, timed-out, failed or stale responses can never edit a document,
  and a failed invocation never leaves a partial edit.
- A process transport for real extensions terminates the process on
  timeout/cancel and frames the same JSON messages; the reference host enforces
  these checks around in-process backends too.

## Using the extension host in the editor

Installed extensions are discovered from `$XDG_DATA_HOME/rustpad/extensions`
(or `~/.local/share/rustpad/extensions`) without starting any process or
granting any capability. The **Tools > Extensions** menu and the window actions
`win.extension-enable`, `win.extension-disable`, `win.extension-invoke` and
`win.extension-cancel` explicitly opt in an extension with the selected grants,
disable it, invoke a versioned command, or cancel an in-flight call. These
window-wide controls remain reachable while a read-only large-file viewer tab
is active; document commands still refuse the viewer's editor placeholder.
The menu offers each capability set required by the extension's commands and
a combined grant when commands need different capabilities. Choose
`selection.read` alone when the extension only needs the selected byte range.
Enabling, disabling, invoking and cancelling run on worker threads so a slow or
failed extension never blocks the GTK thread. An extension edit is applied to
the live document only after its document id and revision are rechecked and is
one native Undo step.

## Example manifest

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

Error codes include `not_enabled`, `protocol_mismatch`, `invalid_manifest`,
`unknown_command`, `command_version_mismatch`, `capability_denied`,
`wrong_document`, `stale_document`, `invalid_snapshot`, `invalid_edit`,
`read_only_document`, `invalid_timeout`, `timeout`, `cancelled`,
`extension_failure`, `panicked` and `invalid_response`.
