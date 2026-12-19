# User commands

Configured user commands are an opt-in convenience for running an external
program you configure. They are **launched only through an explicit editor
action** (a menu item or command palette entry). Opening, loading, formatting
or inspecting a document never starts a process.

## Configuration

Add entries as `[[tools.commands]]` in `settings.toml`:

```toml
[[tools.commands]]
id = "example"
label = "Example"
program = "/usr/bin/printf"
args = ["hello"]
timeout_ms = 10000
max_output_bytes = 1048576
```

| Field | Required | Meaning |
| --- | --- | --- |
| `id` | yes | Stable non-empty command id (max 128 UTF-8 bytes), unique in the file |
| `label` | no | Display label; falls back to `id` |
| `program` | yes | Executable path or name resolved through the process API |
| `args` | no | Array of literal argument strings (default empty) |
| `timeout_ms` | no | Per-command runtime limit in milliseconds; default from `performance.command_timeout_ms` (10,000 ms), range `1..=3,600,000` |
| `max_output_bytes` | no | Per-command captured stdout/stderr limit; default from `performance.max_output_bytes` (1 MiB), range `1..=1 GiB` |

Up to 64 commands are accepted. Invalid entries are ignored with diagnostics;
valid entries still load.

## Argument passing and placeholders

Every argument is passed **directly to the process API as one argv element**.
No shell is involved: quoting, shell expansion, pipes, redirection and glob
expansion are never interpreted by RustPad. A path containing spaces or Turkish
characters stays inside its single argument.

In Preferences, enter one argument per line. Select **Use a JSON array** to
edit exact arguments that include line breaks or empty strings.

Argument templates support two placeholders:

- `{file}` expands to the active document's saved path;
- `{dir}` expands to the document's parent directory (falling back to the
  configured working directory for an untitled document).

The expanded path stays inside that single argument. Braces that are not exact
placeholders are left literal, so filters such as `{a: .a}` need no escaping.
If `{file}` is used on an untitled document (or `{dir}` has no fallback), the
command fails cleanly before spawning anything.

A display preview shell-quotes program and arguments for readability, but
execution never goes through a shell.

## Failures, bounds and cancellation

- Each run has a runtime limit (default 10 seconds from settings, configurable
  per command) and bounds each captured stream by `max_output_bytes` (default
  1 MiB from settings, configurable per command). Output beyond the limit is
  truncated and marked as truncated; total produced bytes are still reported.
- The child receives no stdin and runs in its own process group on Unix so
  cancellation and timeout terminate helpers too.
- Runs are checked for cancellation through the shared editor cancellation
  token. A cancelled, timed-out, failed, signalled, unspawnable or truncated run
  produces no document edit.
- Failures are surfaced in the status/message area with exit status, timeout,
  cancellation, spawn failure or capture error details.
- Only successful complete stdout can be converted to an edit, and that edit
  carries the document id and revision that was current when the command began.
  It is applied only if the live document still matches; a stale revision or
  different document discards the edit and leaves text and undo untouched.
- Applying a successful output edit is one native Undo step.

Configured user commands are excluded from macro recording.
