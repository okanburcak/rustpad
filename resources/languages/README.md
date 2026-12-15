# Language Detection Resources

This directory contains metadata for language detection in RustPad.

GtkSourceView ships its own language definition files (*.lang files) at the system
level. This module provides the integration layer that:

1. Discovers all available GtkSourceView languages
2. Detects languages from filename extensions, exact filename matches, and
   content heuristics (shebang lines, XML declarations, JSON structure)
3. Allows per-tab manual language overrides that survive tab switches
4. Exposes every language in the Language menu alongside "Plain Text"

## Language Detection Priority

1. **Manual override** (user-selected, per-tab) — always wins
2. **Filename extension** — e.g. `.rs` → Rust, `.java` → Java, `.sql` → SQL
3. **Exact filename** — e.g. `Makefile` → Makefile, `Dockerfile` → Dockerfile
4. **Content heuristics** — shebang lines, `<?xml`, `{ }` JSON, SQL keywords
5. **Plain Text** — fallback when nothing matches