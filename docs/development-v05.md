# RustPad v0.5 developer tools

Carry forward all existing behavior and tests, including search scopes, safe
folder replacement, session recovery, encoding, watch conflicts and
read-only guards. Use the existing editor snapshots, revision checks and
undo transactions. Tools analyze immutable UTF-8 snapshots, and the GTK
thread alone applies approved edits to a current document. Respect Selection
when present. Preserve untouched bytes and line endings. A direct tool edit
is one native editor user action. Invalid, stale or read-only targets remain
unchanged. Prefix real registered Cargo tests with the lower-case ticket ID.

The tools crate already depends on the JSON/XML formatter crates and now
also on rustpad-search, base64, sha2, crc32fast and uuid. Use the existing
validator and PCRE2 work/cancellation bounds. Keep duplicate JSON keys and
literal token byte offsets in the tree. Preserve SQL comments, quotes and
placeholders. Limit parsing or diff work where it is driven by document
size. Use one immutable change model for conflict comparison and tab diff.

JWT inspection is entirely local and read-only. Label it unverified. Keep
the token and decoded contents out of logs, telemetry, document
modifications, navigation history, session state and on-disk files. Use
synthetic data for tests. Base64 and URI decoding must distinguish invalid
syntax from binary or non-UTF-8 data and avoid lossy insertion. SHA-256 and
the additional checksum need published test vectors and clear labels for
raw file bytes versus editor text. Generate UUID v4 with the crate's system
randomness and group a batch into one Undo.

T078 wires all tools into the actual GTK Tools menu, including entry points
from conflict compare and log following. Include parameterized actions where
needed. Verify from the real window that the menus are reachable, duplicates
do not shadow shortcuts, read-only tools remain available, and mutating tools
refuse a protected document. Use 0.5.0 and update README.md for this release
with shipped tools, examples, Ubuntu installation and current limitations.
The release checks exercise all tools offline in live tests named
t078_live_source_previews, t078_live_reversible_text_tools,
t078_live_local_token_and_checksum_tools and t078_live_tools_menu_and_permissions.
