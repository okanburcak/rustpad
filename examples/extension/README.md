# RustPad example extension

A harmless, opt-in sample extension for the RustPad v1.0 extension host. It
never edits documents and requests only `document.read`:

- `example.ping` (version 1) requires no capabilities and returns a greeting.
- `example.word-count` (version 1) requires `document.read` and reports the
  number of whitespace-separated words in the active document.

## Files

- `manifest.json` — version 1.0 protocol manifest with the extension id
  `example.count`, declared capabilities and command descriptors.
- `launch.json` — process launch configuration (`python3 -u extension.py`).
- `extension.py` — newline-delimited JSON implementation of the handshake,
  invoke and shutdown messages.

## Enable, invoke, disable and restart

Install the extension by copying this directory under the RustPad extensions
directory, or point `PluginHostConfig::with_extensions_dir` directly at this
directory. Extensions are never started unless explicitly enabled:

```rust
use rustpad_extensions::api::Capability;
use rustpad_extensions::host::{ExtensionState, PluginHost, PluginHostConfig, EXAMPLE_EXTENSION_ID};

let mut host = PluginHost::new(
    PluginHostConfig::new()
        .with_extensions_dir("examples/extension")
        .grant(Capability::DocumentRead),
);
assert_eq!(
    host.extension(EXAMPLE_EXTENSION_ID).unwrap().state,
    ExtensionState::Disabled
);

host.enable(EXAMPLE_EXTENSION_ID).unwrap();
host.invoke_command(
    EXAMPLE_EXTENSION_ID,
    "example.ping",
    None,
    serde_json::json!({}),
    Default::default(),
).unwrap();
host.disable(EXAMPLE_EXTENSION_ID).unwrap();
host.restart(EXAMPLE_EXTENSION_ID).unwrap();
```

`disable` terminates the extension process. `restart` starts a fresh process
with a cleared request budget. Incompatible, malformed or crashing extensions
only mark their own status as failed/incompatible; RustPad's built-in features
remain available with no extension installed or enabled.
