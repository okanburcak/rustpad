use super::Diagnostic;

/// Minify JSON by removing all insignificant whitespace.
/// Preserves strings, numbers, literals, and structure exactly.
/// Returns an error with position details for invalid input.
pub fn minify(input: &str) -> Result<String, Diagnostic> {
    let mut output = String::with_capacity(input.len());
    Minifier::new(input, &mut output).minify()?;
    Ok(output)
}

struct Minifier<'a> {
    input: &'a str,
    pos: usize,
    output: &'a mut String,
}

impl<'a> Minifier<'a> {
    fn new(input: &'a str, output: &'a mut String) -> Self {
        Self {
            input,
            pos: 0,
            output,
        }
    }

    fn error(&self, message: &str) -> Diagnostic {
        let mut line = 1;
        let mut column = 1;
        let mut chars = self.input[..self.pos].chars().peekable();
        while let Some(c) = chars.next() {
            if matches!(c, '\r' | '\n') {
                if c == '\r' {
                    chars.next_if_eq(&'\n');
                }
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
        }
        Diagnostic {
            line,
            column,
            message: message.into(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.pos).copied()
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn emit(&mut self, text: &str) {
        self.output.push_str(text);
    }

    /// Skip insignificant whitespace (spaces, tabs, newlines, carriage returns).
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn minify(&mut self) -> Result<(), Diagnostic> {
        if self.input.starts_with('\u{feff}') {
            let bom_len = '\u{feff}'.len_utf8();
            self.emit(&self.input[..bom_len]);
            self.pos = bom_len;
        }
        // Each nonempty container leaves its closing delimiter on the stack.
        let mut stack = Vec::new();
        self.skip_ws();
        'value: loop {
            let start = self.pos;
            match self.peek() {
                Some(open @ (b'{' | b'[')) => {
                    let close = if open == b'{' { b'}' } else { b']' };
                    self.pos += 1;
                    self.emit(&self.input[start..self.pos]);
                    self.skip_ws();
                    if !self.take(close) {
                        stack.push(close);
                        self.item(close)?;
                        continue 'value;
                    }
                    self.emit(&self.input[self.pos - 1..self.pos]);
                }
                _ => {
                    self.scalar()?;
                    self.emit(&self.input[start..self.pos]);
                }
            }
            self.skip_ws();
            while let Some(&close) = stack.last() {
                if self.take(b',') {
                    self.emit(",");
                    self.skip_ws();
                    // The next element is a fresh value: parse it before
                    // looking for another delimiter.
                    self.item(close)?;
                    continue 'value;
                }
                if !self.take(close) {
                    return Err(self.error(if close == b'}' {
                        "Expected ',' or '}'"
                    } else {
                        "Expected ',' or ']'"
                    }));
                }
                stack.pop();
                self.emit(&self.input[self.pos - 1..self.pos]);
                self.skip_ws();
            }
            return if self.peek().is_none() {
                Ok(())
            } else {
                Err(self.error("Unexpected text after JSON value"))
            };
        }
    }

    fn item(&mut self, close: u8) -> Result<(), Diagnostic> {
        if close == b'}' {
            let start = self.pos;
            self.string()?;
            self.emit(&self.input[start..self.pos]);
            self.skip_ws();
            if !self.take(b':') {
                return Err(self.error("Expected ':' after object key"));
            }
            self.emit(":");
            self.skip_ws();
        }
        Ok(())
    }

    fn scalar(&mut self) -> Result<(), Diagnostic> {
        let literal = match self.peek() {
            Some(b'"') => return self.string(),
            Some(b'-' | b'0'..=b'9') => return self.number(),
            Some(b't') => "true",
            Some(b'f') => "false",
            Some(b'n') => "null",
            _ => return Err(self.error("Expected a JSON value")),
        };
        for byte in literal.bytes() {
            if !self.take(byte) {
                return Err(self.error(&format!("Expected '{literal}'")));
            }
        }
        Ok(())
    }

    fn digits(&mut self) -> Result<(), Diagnostic> {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(self.error("Expected a digit"));
        }
        Ok(())
    }

    fn number(&mut self) -> Result<(), Diagnostic> {
        self.take(b'-');
        if !self.take(b'0') {
            self.digits()?;
        }
        if self.take(b'.') {
            self.digits()?;
        }
        if self.take(b'e') || self.take(b'E') {
            if !self.take(b'+') {
                self.take(b'-');
            }
            self.digits()?;
        }
        Ok(())
    }

    fn string(&mut self) -> Result<(), Diagnostic> {
        if !self.take(b'"') {
            return Err(self.error("Expected a quoted object key"));
        }
        loop {
            match self.peek() {
                None => return Err(self.error("Unterminated string")),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(());
                }
                Some(0..=31) => return Err(self.error("Unescaped control character")),
                Some(b'\\') => {
                    self.pos += 1;
                    match self.peek() {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                            self.pos += 1
                        }
                        Some(b'u') => {
                            self.pos += 1;
                            for _ in 0..4 {
                                if !self.peek().is_some_and(|b| b.is_ascii_hexdigit()) {
                                    return Err(self.error("Expected a hexadecimal digit"));
                                }
                                self.pos += 1;
                            }
                        }
                        _ => return Err(self.error("Invalid string escape")),
                    }
                }
                Some(_) => self.pos += 1,
            }
        }
    }
}

#[cfg(test)]
mod t010_tests {
    use super::*;

    fn round_trip(input: &str) {
        let minified = minify(input).unwrap();
        // Minified output must not contain any whitespace outside strings
        assert!(
            !minified
                .as_bytes()
                .windows(2)
                .any(|w| matches!(w[1], b' ' | b'\t' | b'\n' | b'\r')),
            "minified output contains whitespace: {minified:?}"
        );
        // Must round-trip through pretty-print
        let pretty = super::super::pretty_print(&minified).unwrap();
        let re_minified = minify(&pretty).unwrap();
        assert_eq!(minified, re_minified, "round trip mismatch");
    }

    #[test]
    fn t010_strings_with_spaces_survive() {
        // Structural whitespace goes; whitespace inside the string stays.
        let input = r#"{"key": "hello world with spaces"}"#;
        let minified = minify(input).unwrap();
        assert_eq!(minified, r#"{"key":"hello world with spaces"}"#);
        assert!(minified.contains("\"hello world with spaces\""));
    }

    #[test]
    fn t010_strings_with_escaped_newlines_survive() {
        // Escape sequences are copied verbatim, never decoded.
        let input = r#"{"msg": "line1\nline2\t\r"}"#;
        let minified = minify(input).unwrap();
        assert_eq!(minified, r#"{"msg":"line1\nline2\t\r"}"#);
        assert!(!minified.contains('\n'));
    }

    #[test]
    fn t010_urls_survive() {
        let input = r#"{"url": "https://example.com/path?q=hello world"}"#;
        let minified = minify(input).unwrap();
        assert_eq!(
            minified,
            r#"{"url":"https://example.com/path?q=hello world"}"#
        );
    }

    #[test]
    fn t010_numbers_survive_round_trip() {
        let cases = [
            r#"{"a": 42}"#,
            r#"{"a": -17}"#,
            r#"{"a": 3.14159}"#,
            r#"{"a": 6.022e23}"#,
            r#"{"a": 1.20e+03}"#,
            r#"{"a": -1.602e-19}"#,
            r#"{"a": 0}"#,
            r#"{"a": -0}"#,
            r#"{"a": 1e-9999}"#,
            r#"{"a": 123456789012345678901234567890}"#,
        ];
        for input in cases {
            let minified = minify(input).unwrap();
            let pretty = super::super::pretty_print(input).unwrap();
            let re_minified = minify(&pretty).unwrap();
            assert_eq!(minified, re_minified, "round trip mismatch for {input}");
        }
    }

    #[test]
    fn t010_duplicate_keys_survive_round_trip() {
        let input = r#"{"a": 1, "a": 2, "b": 3, "b": 4}"#;
        round_trip(input);
        let minified = minify(input).unwrap();
        let pretty = super::super::pretty_print(input).unwrap();
        let re_minified = minify(&pretty).unwrap();
        assert_eq!(minified, re_minified);
    }

    #[test]
    fn t010_basic_minify() {
        let input = r#"{
  "name": "RustPad",
  "version": "0.1.0"
}"#;
        let expected = r#"{"name":"RustPad","version":"0.1.0"}"#;
        assert_eq!(minify(input).unwrap(), expected);
        round_trip(input);
    }

    #[test]
    fn t010_nested_minify() {
        let input = r#"{
  "z": [
    true,
    {
      "a": []
    },
    null
  ],
  "a": {}
}"#;
        let expected = r#"{"z":[true,{"a":[]},null],"a":{}}"#;
        assert_eq!(minify(input).unwrap(), expected);
    }

    #[test]
    fn t010_invalid_input_returns_error() {
        let invalid_cases = [
            "",
            " ",
            "01",
            "-",
            "+1",
            "1.",
            "NaN",
            "1e",
            "tru",
            "false null",
            "[1 2]",
            "{x:1}",
            "{\"x\":1,}",
            "[}",
            "\"abc",
            "\"a\nb\"",
            r#""\q""#,
            "/* */1",
        ];
        for input in &invalid_cases {
            let result = minify(input);
            assert!(result.is_err(), "expected error for {input:?}");
        }
    }

    #[test]
    fn t010_invalid_no_replacement() {
        // The diagnostic must be a proper error, not panicking or producing output
        let result = minify("[1,]");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(!err.message.is_empty());
        assert!(err.line >= 1);
        assert!(err.column >= 1);
    }

    /// Regression: after a ',' the minifier must parse the following value
    /// rather than looking for another delimiter.
    #[test]
    fn t010_multiple_elements_after_comma() {
        let input = "[1, [2, 3], {\"a\": [4, 5], \"b\": {\"c\": null}}, \"x\"]";
        assert_eq!(
            minify(input).unwrap(),
            "[1,[2,3],{\"a\":[4,5],\"b\":{\"c\":null}},\"x\"]"
        );
        let err = minify("[1, 2,, 3]").unwrap_err();
        assert_eq!((err.line, err.column), (1, 7));
    }

    #[test]
    fn t010_empty_structures() {
        let input = r#"{"empty": {}, "arr": []}"#;
        assert_eq!(minify(input).unwrap(), r#"{"empty":{},"arr":[]}"#);
        // Whitespace inside empty containers is insignificant too.
        assert_eq!(
            minify("{ \"o\" : { \n }, \"a\" : [\t] }").unwrap(),
            r#"{"o":{},"a":[]}"#
        );
    }

    #[test]
    fn t010_bom_preserved() {
        let input = "\u{feff}{\"a\": 1}";
        let minified = minify(input).unwrap();
        assert!(minified.starts_with('\u{feff}'));
        assert_eq!(minified, "\u{feff}{\"a\":1}");
    }

    #[test]
    fn t010_top_level_scalars() {
        for s in ["true", "false", "null", "-0", "1e-9999", r#""hello""#] {
            let input = format!(" \t{s}\n");
            let minified = minify(&input).unwrap();
            assert_eq!(minified, s, "failed for {input:?}");
        }
    }

    #[test]
    fn t010_whitespace_inside_strings_preserved() {
        // Tab and newline inside a string must be preserved (as escaped form)
        let input = r#"{"tab": "\t", "nl": "\n", "spaces": "   "}"#;
        let minified = minify(input).unwrap();
        assert_eq!(minified, r#"{"tab":"\t","nl":"\n","spaces":"   "}"#);
    }

    #[test]
    fn t010_minify_identity_for_compact_input() {
        let input = r#"{"compact":true,"arr":[1,2,3]}"#;
        assert_eq!(minify(input).unwrap(), input);
    }

    #[test]
    fn t010_unicode_scalar_columns() {
        // Unicode characters in keys/values must be preserved
        let input = r#"{"şehir": "İzmir", "amount": 1.20e+03}"#;
        assert_eq!(
            minify(input).unwrap(),
            r#"{"şehir":"İzmir","amount":1.20e+03}"#
        );
    }

    #[test]
    fn t010_minify_matches_fixture() {
        // Test with the valid_json_01 fixture expectation from index.json
        let input = "{\n  \"name\": \"RustPad\",\n  \"version\": \"0.1.0\",\n  \"features\": [\"highlighting\", \"formatting\", \"validation\", \"minification\"],\n  \"settings\": {\n    \"tab_size\": 4,\n    \"wrap_width\": 120,\n    \"show_line_numbers\": true\n  },\n  \"empty_array\": [],\n  \"null_value\": null,\n  \"boolean_true\": true,\n  \"boolean_false\": false,\n  \"unicode_key\": \"üñîçödé\"\n}";
        let expected = "{\"name\":\"RustPad\",\"version\":\"0.1.0\",\"features\":[\"highlighting\",\"formatting\",\"validation\",\"minification\"],\"settings\":{\"tab_size\":4,\"wrap_width\":120,\"show_line_numbers\":true},\"empty_array\":[],\"null_value\":null,\"boolean_true\":true,\"boolean_false\":false,\"unicode_key\":\"üñîçödé\"}";
        assert_eq!(minify(input).unwrap(), expected);
    }
}
