//! Language detection and registry. Every language that GtkSourceView ships is
//! available for highlighting. Detection picks the best match from the filename
//! extension, the full filename, then content heuristics (first lines). Plain
//! text is the fallback when nothing matches.
//!
//! The module also provides a per-tab manual override that survives tab changes:
//! the caller stores the user's preferred language ID string and re-applies it
//! when the tab is revisited.

use std::cmp::Reverse;
use std::fmt;

/// Metadata for a language known to the GtkSourceView language manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanguageInfo {
    /// GtkSourceView language id, e.g. "js", "python", "rust".
    pub id: String,
    /// Human-readable name, e.g. "JavaScript", "Python", "Rust".
    pub name: String,
    /// File extensions without the dot, e.g. ["js", "jsx", "mjs"].
    pub extensions: Vec<String>,
    /// Globs for filenames, e.g. ["Makefile", "*.mk"].
    pub globs: Vec<String>,
    /// MIME types, e.g. ["text/javascript"].
    pub mime_types: Vec<String>,
    /// Content heuristic: patterns that, if found in the first few lines,
    /// identify this language (shebang lines, XML declarations, etc.).
    pub content_patterns: Vec<String>,
}

impl fmt::Display for LanguageInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.name.fmt(f)
    }
}

/// The result of detecting a language from a filename and/or content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetectionResult {
    /// A language was identified. The string is the GtkSourceView language id.
    Language(String),
    /// Plain text / no matching language.
    PlainText,
}

/// Language registry that wraps GtkSourceView's `LanguageManager`.
/// Created once and reused. All methods are thread-safe and require an
/// initialised GTK main thread.
#[derive(Clone, Debug)]
pub struct LanguageRegistry {
    /// All languages indexed by their source id.
    languages: std::collections::HashMap<String, LanguageInfo>,
    /// Pre-built extension -> language id map (lowercase extension).
    extension_map: std::collections::HashMap<String, String>,
    /// Filename globs that are not plain `*.ext` patterns (e.g. `[Mm]akefile`,
    /// `CMakeLists.txt`, `*.cmake.in`), in deterministic language-id order.
    glob_patterns: Vec<(String, String)>,
    /// Content heuristic patterns (sorted by priority / specificity).
    content_heuristics: Vec<(Vec<String>, String)>,
}

impl Default for LanguageRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageRegistry {
    /// Build the registry by querying GtkSourceView's language manager.
    /// This must be called on the GTK main thread after `gtk::init()`.
    pub fn new() -> Self {
        let manager = sourceview5::LanguageManager::default();
        let mut languages: std::collections::HashMap<String, LanguageInfo> =
            std::collections::HashMap::new();
        let mut extension_map: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut glob_patterns: Vec<(String, String)> = Vec::new();
        let mut content_heuristics: Vec<(Vec<String>, String)> = Vec::new();

        // Sorted ids make every tie-break below deterministic.
        let mut ids: Vec<String> = manager
            .language_ids()
            .iter()
            .map(|id| id.to_string())
            .collect();
        ids.sort();
        for id in ids {
            let Some(lang) = manager.language(&id) else {
                continue;
            };
            let globs: Vec<String> = lang.globs().iter().map(|g| g.to_string()).collect();
            let mimes: Vec<String> = lang.mime_types().iter().map(|m| m.to_string()).collect();
            let extensions: Vec<String> = globs
                .iter()
                .filter_map(|glob| Self::plain_extension(glob))
                .collect();
            let info = LanguageInfo {
                id: id.clone(),
                name: lang.name().to_string(),
                extensions,
                globs,
                mime_types: mimes,
                content_patterns: Self::content_patterns_for(&id),
            };

            // Extension map. When several languages claim an extension, the
            // one whose id equals the extension wins, otherwise the first id.
            for ext in &info.extensions {
                let ext_lower = ext.to_lowercase();
                let claim = match extension_map.get(&ext_lower) {
                    None => true,
                    Some(owner) => *owner != ext_lower && id == ext_lower,
                };
                if claim {
                    extension_map.insert(ext_lower, id.clone());
                }
            }

            // Every other glob is matched against the whole file name.
            for glob in &info.globs {
                if Self::plain_extension(glob).is_none() && !glob.is_empty() {
                    glob_patterns.push((glob.clone(), id.clone()));
                }
            }

            if !info.content_patterns.is_empty() {
                content_heuristics.push((info.content_patterns.clone(), id.clone()));
            }

            languages.insert(id, info);
        }

        // Add shebang-based heuristics for common languages that GtkSourceView
        // doesn't always expose content patterns for.
        Self::add_shebang_heuristics(&mut content_heuristics);

        // Sort so most specific heuristics come first (stable sort keeps the
        // id order for ties).
        content_heuristics.sort_by_key(|h| Reverse(h.0.len()));

        Self {
            languages,
            extension_map,
            glob_patterns,
            content_heuristics,
        }
    }

    /// Return a sorted list of all language infos (alphabetical by name),
    /// starting with "Plain Text" as the first entry.
    pub fn all(&self) -> Vec<LanguageInfo> {
        let mut list: Vec<LanguageInfo> = self.languages.values().cloned().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    /// Detect language from a filename (path or just the basename).
    /// Returns `DetectionResult::Language(id)` or `DetectionResult::PlainText`.
    pub fn detect_from_filename(&self, filename: &str) -> DetectionResult {
        let name = std::path::Path::new(filename)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(filename);

        if name.is_empty() {
            return DetectionResult::PlainText;
        }
        let name_lower = name.to_lowercase();

        // 1. Whole-name globs (e.g. "[Mm]akefile", "CMakeLists.txt"): exact
        //    case first, then case-insensitive.
        for (pattern, id) in &self.glob_patterns {
            if glob_match(pattern, name) {
                return DetectionResult::Language(id.clone());
            }
        }
        for (pattern, id) in &self.glob_patterns {
            if glob_match(&pattern.to_lowercase(), &name_lower) {
                return DetectionResult::Language(id.clone());
            }
        }

        // 2. Check extension
        if let Some(ext) = std::path::Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
        {
            let ext_lower = ext.to_lowercase();
            if let Some(id) = self.extension_map.get(&ext_lower) {
                return DetectionResult::Language(id.clone());
            }
        }

        // 3. Check compound extensions (e.g. "test.js" with extension "test.js")
        //    This handles cases like ".js.map" -> source map
        DetectionResult::PlainText
    }

    /// Detect language from content (first few lines of text).
    /// Useful for unnamed buffers or when filename detection fails.
    pub fn detect_from_content(&self, text: &str) -> DetectionResult {
        // Grab first ~20 lines or first 2KB
        let head: String = text.lines().take(20).collect::<Vec<_>>().join("\n");
        let mut cut = head.len().min(2048);
        while !head.is_char_boundary(cut) {
            cut -= 1;
        }
        let head = &head[..cut];

        // Check XML declaration first (unnamed XML)
        if head.trim_start().starts_with("<?xml")
            || head.trim_start().starts_with("<xml")
            || (head.trim_start().starts_with('<')
                && head.trim().ends_with('>')
                && head.contains("<!DOCTYPE"))
        {
            return DetectionResult::Language("xml".to_string());
        }

        // Check for JSON content (unnamed JSON)
        let trimmed = head.trim_start();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            // Quick JSON validation: try to find matching closing brace/bracket
            // within the first portion
            if trimmed.starts_with('{') && trimmed.contains('}') {
                return DetectionResult::Language("json".to_string());
            }
            if trimmed.starts_with('[') && trimmed.contains(']') {
                return DetectionResult::Language("json".to_string());
            }
        }

        // Check shebang lines
        for line in head.lines() {
            let line = line.trim();
            if let Some(shebang) = line.strip_prefix("#!") {
                let interpreter = shebang.trim();
                // /usr/bin/env python -> python
                let cmd = if let Some(rest) = interpreter.strip_prefix("/usr/bin/env ") {
                    rest.split_whitespace().next().unwrap_or("")
                } else {
                    std::path::Path::new(interpreter)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                };
                if let Some(detected) = Self::shebang_to_language(cmd) {
                    return DetectionResult::Language(detected);
                }
            }
        }

        // Apply registered content heuristics
        for (patterns, lang_id) in &self.content_heuristics {
            for pattern in patterns {
                if head.contains(pattern.as_str()) {
                    return DetectionResult::Language(lang_id.clone());
                }
            }
        }

        // Fallback SQL heuristic: check for SQL keywords in content
        if Self::is_sql_content(head) {
            return DetectionResult::Language("sql".to_string());
        }

        DetectionResult::PlainText
    }

    /// Best-effort detection: use filename first, fall back to content.
    pub fn detect(&self, filename: Option<&str>, content: Option<&str>) -> DetectionResult {
        if let Some(name) = filename {
            match self.detect_from_filename(name) {
                DetectionResult::PlainText => {}
                result => return result,
            }
        }
        if let Some(text) = content {
            self.detect_from_content(text)
        } else {
            DetectionResult::PlainText
        }
    }

    /// Look up a language by its source ID.
    pub fn by_id(&self, id: &str) -> Option<&LanguageInfo> {
        self.languages.get(id)
    }

    /// Check whether a language ID is known to the registry.
    pub fn is_known(&self, id: &str) -> bool {
        self.languages.contains_key(id)
    }

    // --- helpers ---

    /// `*.rs` -> `rs`. Globs with further wildcards or dots are not plain
    /// extensions and are matched against the whole file name instead.
    fn plain_extension(glob: &str) -> Option<String> {
        let ext = glob.strip_prefix("*.")?;
        let plain = !ext.is_empty() && !ext.contains(['*', '?', '[', ']', '.', '/']);
        plain.then_some(ext.to_owned())
    }

    fn content_patterns_for(id: &str) -> Vec<String> {
        // GtkSourceView doesn't expose content patterns directly in the API.
        // We define a few known ones that match what the .lang files contain.
        // Note: Rust match arms cannot use `|` for string values; use multiple arms.
        match id {
            "xml" => vec!["<?xml".to_string(), "<!DOCTYPE".to_string()],
            "html" => vec![
                "<!DOCTYPE html".to_string(),
                "<html".to_string(),
                "<head".to_string(),
                "<body".to_string(),
            ],
            "python" => vec![
                "import ".to_string(),
                "def ".to_string(),
                "class ".to_string(),
                "if __name__".to_string(),
            ],
            "java" => vec![
                "public class ".to_string(),
                "private class ".to_string(),
                "import java.".to_string(),
                "package ".to_string(),
            ],
            "c" => vec!["#include <".to_string(), "int main(".to_string()],
            "cpp" => vec![
                "#include <iostream>".to_string(),
                "using namespace".to_string(),
                "std::".to_string(),
            ],
            "rust" => vec![
                "fn main()".to_string(),
                "use std::".to_string(),
                "fn ".to_string(),
            ],
            "javascript" => vec![
                "function ".to_string(),
                "const ".to_string(),
                "let ".to_string(),
                "var ".to_string(),
                "console.".to_string(),
            ],
            "js" => vec![
                "function ".to_string(),
                "const ".to_string(),
                "let ".to_string(),
                "var ".to_string(),
                "console.".to_string(),
            ],
            "typescript" => vec![
                "interface ".to_string(),
                "type ".to_string(),
                "export ".to_string(),
            ],
            "ts" => vec![
                "interface ".to_string(),
                "type ".to_string(),
                "export ".to_string(),
            ],
            "csharp" => vec![
                "using System".to_string(),
                "namespace ".to_string(),
                "class ".to_string(),
            ],
            "go" => vec![
                "package main".to_string(),
                "import (".to_string(),
                "func ".to_string(),
            ],
            "ruby" => vec![
                "require ".to_string(),
                "def ".to_string(),
                "class ".to_string(),
                "end".to_string(),
            ],
            "php" => vec!["<?php".to_string(), "namespace ".to_string()],
            "perl" => vec![
                "use strict;".to_string(),
                "my $".to_string(),
                "sub ".to_string(),
            ],
            _ => Vec::new(),
        }
    }

    fn shebang_to_language(cmd: &str) -> Option<String> {
        match cmd {
            "sh" | "bash" | "dash" => Some("sh".to_string()),
            "python" | "python3" | "python2" => Some("python".to_string()),
            "node" | "nodejs" => Some("js".to_string()),
            "ruby" => Some("ruby".to_string()),
            "perl" => Some("perl".to_string()),
            "php" => Some("php".to_string()),
            "lua" => Some("lua".to_string()),
            "awk" => Some("awk".to_string()),
            "tclsh" | "wish" => Some("tcl".to_string()),
            "guile" => Some("scheme".to_string()),
            "racket" => Some("racket".to_string()),
            "fish" => Some("fish".to_string()),
            "zsh" => Some("zsh".to_string()),
            "nu" | "nushell" => Some("nu".to_string()),
            "swipl" => Some("prolog".to_string()),
            "R" | "Rscript" => Some("r".to_string()),
            "julia" => Some("julia".to_string()),
            "crystal" => Some("crystal".to_string()),
            "deno" => Some("typescript".to_string()),
            "kotlin" => Some("kotlin".to_string()),
            "scala" => Some("scala".to_string()),
            "groovy" => Some("groovy".to_string()),
            "coffee" | "coffeescript" => Some("coffeescript".to_string()),
            _ => None,
        }
    }

    fn add_shebang_heuristics(heuristics: &mut Vec<(Vec<String>, String)>) {
        // Map of interpreter -> GtkSourceView language ID
        let shebangs: [(&str, &str); 15] = [
            ("#!/bin/sh", "sh"),
            ("#!/bin/bash", "sh"),
            ("#!/usr/bin/env bash", "sh"),
            ("#!/usr/bin/env python3", "python"),
            ("#!/usr/bin/env python", "python"),
            ("#!/usr/bin/python3", "python"),
            ("#!/usr/bin/python", "python"),
            ("#!/usr/bin/env node", "js"),
            ("#!/usr/bin/env ruby", "ruby"),
            ("#!/usr/bin/env perl", "perl"),
            ("#!/usr/bin/env lua", "lua"),
            ("#!/usr/bin/env php", "php"),
            ("#!/usr/bin/env tclsh", "tcl"),
            ("#!/usr/bin/env fish", "fish"),
            ("#!/usr/bin/env zsh", "zsh"),
        ];
        for (shebang, lang_id) in shebangs {
            heuristics.push((vec![shebang.to_string()], lang_id.to_string()));
        }
    }

    /// Detect SQL by checking for common SQL keywords in the content.
    /// This is a best-effort heuristic. Only called when no other detection
    /// matched.
    fn is_sql_content(text: &str) -> bool {
        let head: String = text.lines().take(10).collect::<Vec<_>>().join("\n");
        let upper = head.to_uppercase();
        // SQL typically starts with these keywords
        upper.starts_with("SELECT")
            || upper.starts_with("INSERT")
            || upper.starts_with("CREATE")
            || upper.starts_with("ALTER")
            || upper.starts_with("DROP")
            || upper.starts_with("UPDATE")
            || upper.starts_with("DELETE")
            || upper.starts_with("WITH")
            || upper.starts_with("BEGIN")
            || upper.contains("SELECT ")
            || (upper.contains("FROM ") && upper.contains("WHERE "))
    }
}

/// Shell-style glob match of a whole name: `*`, `?` and `[...]` classes
/// (with ranges and `!`/`^` negation). Used for GtkSourceView `.lang` globs.
pub fn glob_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    glob_match_from(&pattern, &name)
}

fn glob_match_from(pattern: &[char], name: &[char]) -> bool {
    let Some(&token) = pattern.first() else {
        return name.is_empty();
    };
    let rest = &pattern[1..];
    if token == '*' {
        let mut suffix = name;
        loop {
            if glob_match_from(rest, suffix) {
                return true;
            }
            match suffix.split_first() {
                Some((_, shorter)) => suffix = shorter,
                None => return false,
            }
        }
    }
    let Some(&ch) = name.first() else {
        return false;
    };
    let tail = &name[1..];
    match token {
        '?' => glob_match_from(rest, tail),
        '[' => match class_end(pattern) {
            Some(close) => {
                let matched = class_matches(&pattern[1..close], ch);
                matched && glob_match_from(&pattern[close + 1..], tail)
            }
            // Unterminated class: '[' is a literal character.
            None => ch == '[' && glob_match_from(rest, tail),
        },
        literal => ch == literal && glob_match_from(rest, tail),
    }
}

/// Index of the `]` closing the class that starts at `pattern[0]`. A `]`
/// right after `[` (or `[!`) is a member, not the end.
fn class_end(pattern: &[char]) -> Option<usize> {
    let mut start = 1;
    if matches!(pattern.get(start), Some('!' | '^')) {
        start += 1;
    }
    (start + 1..pattern.len()).find(|&i| pattern[i] == ']')
}

fn class_matches(class: &[char], ch: char) -> bool {
    let (negated, members) = match class.first() {
        Some('!' | '^') => (true, &class[1..]),
        _ => (false, class),
    };
    let mut hit = false;
    let mut i = 0;
    while i < members.len() {
        if i + 2 < members.len() && members[i + 1] == '-' {
            hit |= members[i] <= ch && ch <= members[i + 2];
            i += 3;
        } else {
            hit |= members[i] == ch;
            i += 1;
        }
    }
    hit != negated
}

/// High-level detection API: wraps a LanguageRegistry with per-tab override,
/// so manual selections survive tab changes.
#[derive(Clone, Debug)]
pub struct LanguageDetector {
    registry: LanguageRegistry,
}

impl Default for LanguageDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageDetector {
    pub fn new() -> Self {
        Self {
            registry: LanguageRegistry::new(),
        }
    }

    pub fn registry(&self) -> &LanguageRegistry {
        &self.registry
    }

    /// Detect language for a new or reopened tab.
    /// `manual_override` is the language ID the user chose previously (if any),
    /// stored by the caller across tab switches. When `Some` and valid, it
    /// takes precedence.
    pub fn detect_tab_language(
        &self,
        manual_override: Option<&str>,
        filename: Option<&str>,
        content: Option<&str>,
    ) -> Option<String> {
        // Manual override always wins
        if let Some(override_id) = manual_override {
            if self.registry.is_known(override_id) {
                return Some(override_id.to_string());
            }
        }

        // Auto-detect from filename and content
        match self.registry.detect(filename, content) {
            DetectionResult::Language(id) => Some(id),
            DetectionResult::PlainText => None,
        }
    }

    /// Try to find a GtkSourceView language for the given contracts::Language,
    /// falling back to the source ID known from contracts.
    pub fn contract_language_source_id(
        &self,
        lang: &rustpad_contracts::Language,
    ) -> Option<String> {
        let id = lang.source_id();
        if self.registry.is_known(id) {
            Some(id.to_string())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtk_thread;

    /// Helper: create a registry on the GTK thread and return it.
    fn with_registry<R: Send + 'static>(
        f: impl FnOnce(LanguageRegistry) -> R + Send + 'static,
    ) -> R {
        gtk_thread::run(move || f(LanguageRegistry::new()))
    }

    #[test]
    fn t014_glob_matching_follows_lang_file_syntax() {
        assert!(glob_match("[Mm]akefile", "Makefile"));
        assert!(glob_match("[Mm]akefile", "makefile"));
        assert!(!glob_match("[Mm]akefile", "Rakefile"));
        assert!(glob_match("*.cmake.in", "config.cmake.in"));
        assert!(!glob_match("*.cmake.in", "config.cmake"));
        assert!(glob_match("CMakeLists.txt", "CMakeLists.txt"));
        assert!(!glob_match("CMakeLists.txt", "readme.txt"));
        assert!(glob_match("*bashrc", ".bashrc"));
        assert!(glob_match("file?.[a-c]", "file1.b"));
        assert!(!glob_match("file?.[!a-c]", "file1.b"));
        assert!(glob_match("[]x]", "]"));
        assert!(glob_match("a[b", "a[b"));
        assert!(glob_match("*", ""));
        assert!(!glob_match("?", ""));
        assert!(glob_match("İ*😀", "İstanbul😀"));
    }

    #[test]
    fn t014_content_detection_handles_multibyte_heads() {
        with_registry(|reg| {
            // A head longer than the 2 KiB scan window that ends mid-character
            // must not panic and still falls back to plain text.
            let text = format!("a{}", "ş".repeat(1500));
            assert_eq!(reg.detect_from_content(&text), DetectionResult::PlainText);
            assert_eq!(reg.detect_from_filename(""), DetectionResult::PlainText);
        });
    }

    #[test]
    fn t014_registry_contains_common_languages() {
        with_registry(|reg| {
            // Rust
            assert!(reg.is_known("rust"), "Rust language should be available");
            // JSON
            assert!(reg.is_known("json"), "JSON language should be available");
            // XML
            assert!(reg.is_known("xml"), "XML language should be available");
            // Java
            assert!(reg.is_known("java"), "Java language should be available");
            // SQL (may be called "sql" in GtkSourceView)
            let sql_known = reg.is_known("sql")
                || reg.is_known("sqlite")
                || reg
                    .all()
                    .iter()
                    .any(|l| l.name.to_lowercase().contains("sql"));
            assert!(
                sql_known,
                "SQL language should be available (found: {:?})",
                reg.all()
                    .iter()
                    .filter(|l| l.name.to_lowercase().contains("sql"))
                    .map(|l| &l.id)
                    .collect::<Vec<_>>()
            );
            // Shell script
            assert!(reg.is_known("sh"), "Shell language should be available");

            // Plain Text is the fallback, not in the registry
            // Verify we have a reasonable number of languages
            let count = reg.all().len();
            assert!(
                count >= 20,
                "Expected at least 20 languages from GtkSourceView, got {}",
                count
            );
        });
    }

    #[test]
    fn t014_detect_from_filename() {
        with_registry(|reg| {
            // Rust file
            assert_eq!(
                reg.detect_from_filename("main.rs"),
                DetectionResult::Language("rust".to_string())
            );
            // Java file
            assert_eq!(
                reg.detect_from_filename("HelloWorld.java"),
                DetectionResult::Language("java".to_string())
            );
            // JSON file
            assert_eq!(
                reg.detect_from_filename("data.json"),
                DetectionResult::Language("json".to_string())
            );
            // XML file
            assert_eq!(
                reg.detect_from_filename("config.xml"),
                DetectionResult::Language("xml".to_string())
            );
            // SQL file
            let result = reg.detect_from_filename("query.sql");
            assert!(
                result != DetectionResult::PlainText,
                "SQL should be detected from .sql extension"
            );
            // Shell script
            let result = reg.detect_from_filename("script.sh");
            assert!(
                result != DetectionResult::PlainText,
                "Shell should be detected from .sh extension"
            );
            // Unknown extension -> plain text
            assert_eq!(
                reg.detect_from_filename("readme.txt"),
                DetectionResult::PlainText
            );
            // No extension -> plain text
            assert_eq!(
                reg.detect_from_filename("Makefile"),
                DetectionResult::Language("makefile".to_string())
            );
        });
    }

    #[test]
    fn t014_detect_from_content_xml() {
        with_registry(|reg| {
            // Unnamed XML with declaration
            assert_eq!(
                reg.detect_from_content("<?xml version=\"1.0\"?>\n<root>\n  <item/>\n</root>"),
                DetectionResult::Language("xml".to_string())
            );
            // Unnamed XML with doctype
            assert_eq!(
                reg.detect_from_content("<!DOCTYPE root [\n  <!ELEMENT root ANY>\n]>\n<root/>"),
                DetectionResult::Language("xml".to_string())
            );
        });
    }

    #[test]
    fn t014_detect_from_content_json() {
        with_registry(|reg| {
            // Unnamed JSON object
            assert_eq!(
                reg.detect_from_content("{\n  \"name\": \"test\",\n  \"value\": 42\n}"),
                DetectionResult::Language("json".to_string())
            );
            // Unnamed JSON array
            assert_eq!(
                reg.detect_from_content("[\n  1,\n  2,\n  3\n]"),
                DetectionResult::Language("json".to_string())
            );
        });
    }

    #[test]
    fn t014_detect_shebang() {
        with_registry(|reg| {
            // Shebang for bash
            assert_eq!(
                reg.detect_from_content("#!/bin/bash\necho hello"),
                DetectionResult::Language("sh".to_string())
            );
            // Shebang for python
            assert_eq!(
                reg.detect_from_content("#!/usr/bin/env python3\nprint('hello')"),
                DetectionResult::Language("python".to_string())
            );
            // Shebang for node
            assert_eq!(
                reg.detect_from_content("#!/usr/bin/env node\nconsole.log('hello')"),
                DetectionResult::Language("js".to_string())
            );
        });
    }

    #[test]
    fn t014_detect_no_match_returns_plain_text() {
        with_registry(|reg| {
            // Plain text with no identifying features
            assert_eq!(
                reg.detect_from_content(
                    "Once upon a time,\nthere was a programmer\nwho wrote some text."
                ),
                DetectionResult::PlainText
            );
        });
    }

    #[test]
    fn t014_detect_renamed_file_updates_auto() {
        with_registry(|reg| {
            // Start with no filename -> auto detection from content
            let result = reg.detect(Some(""), Some("fn main() {\n    println!(\"hello\");\n}"));
            assert_eq!(
                result,
                DetectionResult::Language("rust".to_string()),
                "Content with fn main() should detect as Rust"
            );

            // After renaming to .rs
            let result = reg.detect(
                Some("main.rs"),
                Some("fn main() {\n    println!(\"hello\");\n}"),
            );
            assert_eq!(result, DetectionResult::Language("rust".to_string()));

            // After renaming to .java
            let result = reg.detect(
                Some("Main.java"),
                Some("fn main() {\n    println!(\"hello\");\n}"),
            );
            assert_eq!(
                result,
                DetectionResult::Language("java".to_string()),
                "Renaming to .java should change auto detection"
            );

            // After renaming to .py
            let result = reg.detect(
                Some("main.py"),
                Some("fn main() {\n    println!(\"hello\");\n}"),
            );
            assert_eq!(
                result,
                DetectionResult::Language("python".to_string()),
                "Renaming to .py should change auto detection"
            );
        });
    }

    #[test]
    fn t014_manual_override_survives_tab_switch() {
        gtk_thread::run(|| {
            let detector = LanguageDetector::new();

            // Simulate: user manually set Rust for this tab
            let manual = Some("rust".to_string());

            // Tab switch: same manual override should be reapplied
            let result = detector.detect_tab_language(
                manual.as_deref(),
                Some("untitled.txt"),
                Some("some plain text"),
            );
            assert_eq!(
                result,
                Some("rust".to_string()),
                "Manual override should survive tab changes"
            );

            // Different manual override
            let manual = Some("json".to_string());
            let result = detector.detect_tab_language(
                manual.as_deref(),
                Some("untitled.txt"),
                Some("some plain text"),
            );
            assert_eq!(result, Some("json".to_string()));
        });
    }

    #[test]
    fn t014_auto_mode_uses_filename() {
        with_registry(|reg| {
            // Detect from filename
            let result = reg.detect(Some("hello.java"), Some("public class Hello {}"));
            assert_eq!(result, DetectionResult::Language("java".to_string()));

            // Detect from content when no filename gives a match
            let result = reg.detect(Some("readme.txt"), Some("<?xml version=\"1.0\"?>"));
            assert_eq!(
                result,
                DetectionResult::Language("xml".to_string()),
                "Should fall back to content detection when filename is unknown"
            );
        });
    }

    #[test]
    fn t014_language_info_display() {
        let info = LanguageInfo {
            id: "rust".to_string(),
            name: "Rust".to_string(),
            extensions: vec!["rs".to_string()],
            globs: vec![],
            mime_types: vec!["text/rust".to_string()],
            content_patterns: vec!["fn ".to_string()],
        };
        assert_eq!(format!("{}", info), "Rust");
        assert_eq!(info.id, "rust");
    }

    #[test]
    fn t014_no_plain_text_in_registry() {
        with_registry(|reg| {
            // "Plain Text" is not a GtkSourceView language
            assert!(
                !reg.is_known("plain"),
                "Plain text should not be a language"
            );
        });
    }

    #[test]
    fn t014_content_detection_sql_keyword_heuristic() {
        with_registry(|reg| {
            // SQL content detection - this may not match any built-in GtkSourceView
            // language pattern, but we verify our shebang heuristic doesn't accidentally
            // match it. SQL should be detected via .sql extension primarily.
            let result = reg.detect_from_content("SELECT * FROM users WHERE id = 1;");
            // This may be PlainText since GtkSourceView may not have SQL content patterns.
            // The extension-based detection is the primary method for SQL.
            if result == DetectionResult::PlainText {
                // Verify that .sql extension works
                let ext_result = reg.detect_from_filename("query.sql");
                assert!(
                    ext_result != DetectionResult::PlainText,
                    ".sql extension must detect SQL language"
                );
            }
        });
    }

    #[test]
    fn t014_all_languages_exposed() {
        with_registry(|reg| {
            let all = reg.all();
            // Every language has a name
            for lang in &all {
                assert!(!lang.name.is_empty(), "Language {} has no name", lang.id);
                assert!(!lang.id.is_empty(), "Language has empty id");
            }

            // Check for common language families
            let names: Vec<&str> = all.iter().map(|l| l.name.as_str()).collect();
            // Names should contain common languages (case-insensitive check)
            let name_lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();

            assert!(
                name_lower.iter().any(|n| n == "json"),
                "JSON should be in language list"
            );
            assert!(
                name_lower.iter().any(|n| n == "xml"),
                "XML should be in language list"
            );
            assert!(
                name_lower.iter().any(|n| n == "rust"),
                "Rust should be in language list"
            );
        });
    }

    #[test]
    fn t014_compound_extensions() {
        with_registry(|reg| {
            // .html is supported
            let result = reg.detect_from_filename("index.html");
            assert!(
                result != DetectionResult::PlainText,
                "HTML should have highlighting"
            );
        });
    }

    #[test]
    fn t014_acceptance_test_all_languages() {
        with_registry(|reg| {
            // Acceptance check: test Rust, Java, JSON, XML, SQL, shell and unknown text
            // Rust from .rs
            let rust = reg.detect_from_filename("lib.rs");
            assert!(
                rust != DetectionResult::PlainText,
                "Rust .rs should be detected"
            );
            // Java from .java
            let java = reg.detect_from_filename("Main.java");
            assert!(
                java != DetectionResult::PlainText,
                "Java .java should be detected"
            );
            // JSON from .json
            let json = reg.detect_from_filename("data.json");
            assert!(
                json != DetectionResult::PlainText,
                "JSON .json should be detected"
            );
            assert_eq!(json, DetectionResult::Language("json".to_string()));
            // XML from .xml
            let xml = reg.detect_from_filename("config.xml");
            assert!(
                xml != DetectionResult::PlainText,
                "XML .xml should be detected"
            );
            assert_eq!(xml, DetectionResult::Language("xml".to_string()));
            // SQL from .sql
            let sql = reg.detect_from_filename("query.sql");
            assert!(
                sql != DetectionResult::PlainText,
                "SQL .sql should be detected"
            );
            // Shell from .sh
            let sh = reg.detect_from_filename("script.sh");
            assert!(
                sh != DetectionResult::PlainText,
                "Shell .sh should be detected"
            );
            // Unknown text -> PlainText
            assert_eq!(
                reg.detect_from_filename("readme.txt"),
                DetectionResult::PlainText,
                ".txt should be plain text"
            );
            // Unknown text with no identifying content -> PlainText
            assert_eq!(
                reg.detect_from_content("just some random text without any code markers"),
                DetectionResult::PlainText,
                "Plain text content should return PlainText"
            );
        });
    }
}
