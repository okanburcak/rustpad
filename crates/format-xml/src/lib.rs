pub mod minify;

use std::fmt;

/// A diagnostic error with one-based line and column numbers.
#[derive(Debug, Clone, PartialEq)]
pub struct Diagnostic {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at line {}, column {}",
            self.message, self.line, self.column
        )
    }
}

impl std::error::Error for Diagnostic {}

/// Validate that the input is well-formed XML.
/// Returns `Ok(())` on success, or `Err(Diagnostic)` with line/column of the error.
pub fn validate(input: &str) -> Result<(), Diagnostic> {
    let mut parser = XmlParser::new(input);
    parser.parse_document()?;
    Ok(())
}

/// Pretty-print the XML with indentation for element-only sections.
/// Preserves mixed content, `xml:space`, namespaces, comments,
/// declarations, and CDATA sections. Never fetches external entities.
pub fn pretty_print(input: &str) -> Result<String, Diagnostic> {
    let mut parser = XmlParser::new(input);
    let tree = parser.parse_document()?;
    let mut output = String::new();
    format_nodes(&tree, &mut output, 0, true);
    Ok(output)
}

// ---------------------------------------------------------------------------
// Tokenizer / event-based parser
// ---------------------------------------------------------------------------

/// A position in the input (one-based line and column).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pos {
    line: usize,
    col: usize,
}

enum XmlNode<'a> {
    Markup(&'a str),
    Text(&'a str),
    CData(&'a str),
    Element {
        open: &'a str,
        children: Vec<XmlNode<'a>>,
        close: &'a str,
    },
}

// ---------------------------------------------------------------------------
// Diagnostic helpers
// ---------------------------------------------------------------------------

fn diag(line: usize, col: usize, msg: impl Into<String>) -> Diagnostic {
    Diagnostic {
        line,
        column: col,
        message: msg.into(),
    }
}

// ---------------------------------------------------------------------------
// XML Parser
// ---------------------------------------------------------------------------

struct XmlParser<'a> {
    input: &'a str,
    /// Current byte offset
    pos: usize,
    /// Current one-based line number
    line: usize,
    /// One-based Unicode scalar column.
    col: usize,
}

impl<'a> XmlParser<'a> {
    fn new(input: &'a str) -> Self {
        XmlParser {
            input,
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    /// Return the current one-based line and column.
    fn cur_pos(&self) -> Pos {
        Pos {
            line: self.line,
            col: self.col,
        }
    }

    /// Create a diagnostic at the current position.
    fn err(&self, msg: impl Into<String>) -> Diagnostic {
        diag(self.line, self.col, msg)
    }

    /// Create a diagnostic at a saved position.
    fn err_at(&self, pos: Pos, msg: impl Into<String>) -> Diagnostic {
        diag(pos.line, pos.col, msg)
    }

    /// Return remaining input slice.
    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    /// Return whether we've consumed everything.
    fn is_done(&self) -> bool {
        self.pos >= self.input.len()
    }

    fn bump(&mut self) {
        if let Some(ch) = self.rest().chars().next() {
            if ch == '\n' {
                self.line += 1;
                self.col = 1;
            } else {
                self.col += 1;
            }
            self.pos += ch.len_utf8();
        }
    }

    /// Peek at the current byte without consuming.
    fn peek(&self) -> Option<u8> {
        if self.is_done() {
            None
        } else {
            Some(self.input.as_bytes()[self.pos])
        }
    }

    /// Bump and succeed if the next bytes match the literal string (ASCII).
    fn expect_str(&mut self, s: &str) -> Result<(), Diagnostic> {
        let start = self.cur_pos();
        for (i, expected_byte) in s.bytes().enumerate() {
            if self.is_done() || self.input.as_bytes()[self.pos] != expected_byte {
                // Build context snippet
                let ctx = if self.pos < self.input.len() {
                    format!(
                        " (found {:?})",
                        self.rest().chars().take(10).collect::<String>()
                    )
                } else {
                    " (end of input)".to_string()
                };
                return Err(diag(
                    start.line,
                    start.col + i,
                    format!("expected {:?}{}", s, ctx),
                ));
            }
            self.bump();
        }
        Ok(())
    }

    /// Skip whitespace (space, tab, CR, LF) and return true if any skipped.
    fn skip_ws(&mut self) -> bool {
        let mut skipped = false;
        while let Some(b) = self.peek() {
            if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' {
                self.bump();
                skipped = true;
            } else {
                break;
            }
        }
        skipped
    }

    // -----------------------------------------------------------------------
    // Public parsing entry point
    // -----------------------------------------------------------------------

    fn parse_document(&mut self) -> Result<Vec<XmlNode<'a>>, Diagnostic> {
        let mut children = Vec::new();

        // Skip BOM if present
        if self.rest().starts_with('\u{feff}') {
            self.bump();
            children.push(XmlNode::Markup("\u{feff}"));
        }

        // Parse prolog: optional XML declaration, comments, processing instructions, whitespace
        self.parse_prolog(&mut children)?;

        // There must be exactly one root element
        self.skip_ws();
        if self.is_done() {
            return Err(self.err("expected root element, found end of input"));
        }
        let root = self.parse_element(false)?;
        children.push(root);

        // After the root element, allow only comments, PIs, whitespace
        self.parse_misc(&mut children)?;

        Ok(children)
    }

    // -----------------------------------------------------------------------
    // Prolog parsing
    // -----------------------------------------------------------------------

    fn parse_prolog(&mut self, children: &mut Vec<XmlNode<'a>>) -> Result<(), Diagnostic> {
        loop {
            self.skip_ws();
            if self.rest().starts_with("<?") {
                children.push(self.parse_pi()?);
            } else if self.rest().starts_with("<!--") {
                children.push(self.parse_comment()?);
            } else {
                return Ok(());
            }
        }
    }

    fn parse_misc(&mut self, children: &mut Vec<XmlNode<'a>>) -> Result<(), Diagnostic> {
        self.parse_prolog(children)?;
        // After misc, only whitespace and EOF are allowed
        self.skip_ws();
        if !self.is_done() {
            return Err(self.err("unexpected content after root element"));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Content parsing (mixed children of an element)
    // -----------------------------------------------------------------------

    /// Parse content inside an element. Adds children to `children`.
    /// `preserve` indicates if xml:space="preserve" is in effect.
    fn parse_content(
        &mut self,
        children: &mut Vec<XmlNode<'a>>,
        preserve: bool,
    ) -> Result<(), Diagnostic> {
        loop {
            if self.is_done() {
                return Err(self.err("unexpected end of input"));
            }

            // Check for closing tag
            if self.rest().starts_with("</") {
                break;
            }

            let b = self.peek().unwrap();
            if b == b'<' {
                // Could be: <tag>, <!--, <![CDATA[, <?, </
                if self.rest().starts_with("<!--") {
                    let node = self.parse_comment()?;
                    children.push(node);
                } else if self.rest().starts_with("<?") {
                    let node = self.parse_pi()?;
                    children.push(node);
                } else if self.rest().starts_with("<![CDATA[") {
                    let node = self.parse_cdata()?;
                    children.push(node);
                } else if self.rest().starts_with("</") {
                    break;
                } else {
                    // Parse element
                    let node = self.parse_element(preserve)?;
                    children.push(node);
                }
            } else {
                // Text content
                let start = self.pos;
                while let Some(b) = self.peek() {
                    match b {
                        b'<' => break,
                        b'&' => self.read_entity_reference()?,
                        _ => self.bump(),
                    }
                }
                children.push(XmlNode::Text(&self.input[start..self.pos]));
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Element parsing
    // -----------------------------------------------------------------------

    fn parse_element(&mut self, inherit_preserve: bool) -> Result<XmlNode<'a>, Diagnostic> {
        let start = self.pos;
        // Expect '<'
        self.expect_str("<")?;

        // Read element name
        let name = self.read_name()?;

        // Parse attributes
        let mut preserve_space = inherit_preserve;

        loop {
            self.skip_ws();
            let b = self.peek();
            match b {
                Some(b'/') => {
                    self.bump();
                    self.expect_str(">")?;
                    return Ok(XmlNode::Markup(&self.input[start..self.pos]));
                }
                Some(b'>') => {
                    self.bump();
                    break;
                }
                Some(_) => {
                    let (attr_name, attr_value) = self.parse_attribute()?;
                    if attr_name == "xml:space" {
                        preserve_space = attr_value == "preserve" || inherit_preserve;
                    }
                }
                None => {
                    return Err(self.err("unexpected end of input in element tag"));
                }
            }
        }

        let open_end = self.pos;
        // Parse children
        let mut children = Vec::new();
        self.parse_content(&mut children, preserve_space)?;

        // Expect closing tag
        let close_start = self.pos;
        let close_tag_start = self.cur_pos();
        self.expect_str("</")?;
        let close_name = self.read_name()?;
        if close_name != name {
            return Err(diag(
                close_tag_start.line,
                close_tag_start.col,
                format!(
                    "expected closing tag </{}> but found </{}>",
                    name, close_name
                ),
            ));
        }
        self.skip_ws();
        self.expect_str(">")?;

        // Preserve the entire subtree verbatim when whitespace may carry meaning.
        if preserve_space || !is_element_only(&children) {
            return Ok(XmlNode::Markup(&self.input[start..self.pos]));
        }
        Ok(XmlNode::Element {
            open: &self.input[start..open_end],
            children,
            close: &self.input[close_start..self.pos],
        })
    }

    // -----------------------------------------------------------------------
    // Attribute parsing
    // -----------------------------------------------------------------------

    fn parse_attribute(&mut self) -> Result<(&'a str, &'a str), Diagnostic> {
        let name = self.read_name()?;
        self.skip_ws();
        self.expect_str("=")?;
        self.skip_ws();
        let value = self.read_attr_value()?;
        Ok((name, value))
    }

    fn read_attr_value(&mut self) -> Result<&'a str, Diagnostic> {
        let quote = self
            .peek()
            .ok_or_else(|| self.err("expected attribute value"))?;
        if quote != b'"' && quote != b'\'' {
            return Err(self.err("expected quote for attribute value"));
        }
        self.bump(); // consume opening quote
        let start = self.pos;
        loop {
            let b = self
                .peek()
                .ok_or_else(|| self.err("unterminated attribute value"))?;
            if b == quote {
                self.bump(); // consume closing quote
                return Ok(&self.input[start..self.pos - 1]);
            }
            if b == b'<' {
                return Err(self.err("'<' not allowed in attribute value"));
            }
            // Handle character references inside attribute values
            if b == b'&' {
                self.read_entity_reference()?;
            } else {
                self.bump();
            }
        }
    }

    // Name reader (Name production)
    // -----------------------------------------------------------------------

    fn read_name(&mut self) -> Result<&'a str, Diagnostic> {
        let start = self.pos;
        for ch in self.rest().chars() {
            if ch.is_alphabetic()
                || matches!(ch, '_' | ':')
                || (self.pos > start && (ch.is_numeric() || matches!(ch, '-' | '.')))
            {
                self.bump();
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(self.err("expected element name"));
        }
        Ok(&self.input[start..self.pos])
    }

    fn read_entity_reference(&mut self) -> Result<(), Diagnostic> {
        let start = self.cur_pos();
        self.bump();
        if self.peek() == Some(b'#') {
            self.bump();
            let radix = if self.peek() == Some(b'x') {
                self.bump();
                16
            } else {
                10
            };
            let digits = self.pos;
            while self.peek().is_some_and(|b| b.is_ascii_hexdigit()) {
                self.bump();
            }
            let code = u32::from_str_radix(&self.input[digits..self.pos], radix).ok();
            if !matches!(
                code,
                Some(9 | 10 | 13 | 0x20..=0xd7ff | 0xe000..=0xfffd | 0x10000..=0x10ffff)
            ) {
                return Err(self.err_at(start, "invalid character reference"));
            }
        } else {
            // Keep named references opaque and never access external resources.
            self.read_name()?;
        }
        self.expect_str(";")
    }

    fn delimited(&mut self, end: &str) -> Result<&'a str, Diagnostic> {
        let start = self.pos;
        let len = self
            .rest()
            .find(end)
            .ok_or_else(|| self.err(format!("expected {end}")))?;
        let stop = start + len + end.len();
        while self.pos < stop {
            self.bump();
        }
        Ok(&self.input[start..stop])
    }

    fn parse_comment(&mut self) -> Result<XmlNode<'a>, Diagnostic> {
        self.delimited("-->").map(XmlNode::Markup)
    }

    fn parse_pi(&mut self) -> Result<XmlNode<'a>, Diagnostic> {
        self.delimited("?>").map(XmlNode::Markup)
    }

    fn parse_cdata(&mut self) -> Result<XmlNode<'a>, Diagnostic> {
        self.delimited("]]>").map(XmlNode::CData)
    }
}

fn is_element_only(children: &[XmlNode<'_>]) -> bool {
    let mut has_markup = false;
    for child in children {
        match child {
            XmlNode::Text(text) if text.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n')) => {}
            XmlNode::Text(_) | XmlNode::CData(_) => return false,
            _ => has_markup = true,
        }
    }
    has_markup
}

fn format_nodes(nodes: &[XmlNode<'_>], output: &mut String, depth: usize, pretty: bool) {
    for node in nodes {
        // Only element-only lists reach this point. Their text is old indentation.
        if matches!(node, XmlNode::Text(_)) {
            continue;
        }
        if pretty {
            output.push_str(&"  ".repeat(depth));
        }
        match node {
            XmlNode::Markup(raw) | XmlNode::CData(raw) | XmlNode::Text(raw) => output.push_str(raw),
            XmlNode::Element {
                open,
                children,
                close,
            } => {
                output.push_str(open);
                if pretty {
                    output.push('\n');
                }
                format_nodes(children, output, depth + 1, pretty);
                if pretty {
                    output.push_str(&"  ".repeat(depth));
                }
                output.push_str(close);
            }
        }
        if pretty && !matches!(node, XmlNode::Markup("\u{feff}")) {
            output.push('\n');
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn check_valid(xml: &str) {
        assert!(
            validate(xml).is_ok(),
            "validation failed for valid XML:\n{}",
            xml
        );
    }

    fn check_invalid(xml: &str) {
        assert!(
            validate(xml).is_err(),
            "validation should fail for:\n{}",
            xml
        );
    }

    // T005_ prefix tests
    #[test]
    fn t005_valid_simple_element() {
        check_valid("<root/>");
        check_valid("<root></root>");
        check_valid("<root>text</root>");
    }

    #[test]
    fn t005_valid_nested() {
        check_valid("<a><b><c/></b></a>");
    }

    #[test]
    fn t005_valid_with_attributes() {
        check_valid(r#"<root attr="value" />"#);
        check_valid(r#"<root x:y="z"></root>"#);
    }

    #[test]
    fn t005_valid_with_declaration() {
        check_valid(r#"<?xml version="1.0"?><root/>"#);
        check_valid(r#"<?xml version="1.0" encoding="UTF-8"?><root/>"#);
    }

    #[test]
    fn t005_valid_with_comments() {
        check_valid("<root><!-- comment --></root>");
        check_valid("<!-- standalone --><root/>");
    }

    #[test]
    fn t005_valid_with_cdata() {
        check_valid("<root><![CDATA[<greeting>]]></root>");
        check_valid("<root><![CDATA[raw & stuff]]></root>");
    }

    #[test]
    fn t005_valid_mixed_content() {
        // Mixed content should be preserved
        let xml = "<p>Hello <b>world</b> and <i>others</i>.</p>";
        check_valid(xml);
    }

    #[test]
    fn t005_valid_namespaces() {
        let xml = r#"<ns:root xmlns:ns="http://example.com"><ns:child/></ns:root>"#;
        check_valid(xml);
    }

    #[test]
    fn t005_invalid_unclosed() {
        check_invalid("<root>");
        check_invalid("<root><child></root>");
    }

    #[test]
    fn t005_invalid_mismatched_tags() {
        check_invalid("<a><b></a>");
    }

    #[test]
    fn t005_invalid_bad_syntax() {
        check_invalid("<root attr>"); // attribute without value
        check_invalid("<>");
    }

    #[test]
    fn t005_invalid_double_root() {
        // Multiple root elements (no single root element wrapping)
        let xml = "<a/><b/>";
        // This should fail because after first root there's unexpected content
        check_invalid(xml);
    }

    #[test]
    fn t005_pretty_print_basic() {
        let input = "<root><child><grandchild/></child></root>";
        let result = pretty_print(input).unwrap();
        assert!(result.contains("  <child>\n    <grandchild/>\n  </child>\n"));
    }

    #[test]
    fn t005_pretty_print_mixed_preserved() {
        let input = "<p>Hello <b>world</b>!</p>";
        let result = pretty_print(input).unwrap();
        // Mixed content should not be indented/reformatted beyond preserving the sequence
        assert!(result.contains("Hello <b>world</b>!</p>"));
    }

    #[test]
    fn t005_pretty_print_cdata_preserved() {
        let input = "<root><![CDATA[<greeting>]]></root>";
        let result = pretty_print(input).unwrap();
        assert!(result.contains("<![CDATA[<greeting>]]>"));
    }

    #[test]
    fn t005_pretty_print_comments_preserved() {
        let input = "<root><!-- comment --></root>";
        let result = pretty_print(input).unwrap();
        assert!(result.contains("<!-- comment -->"));
    }

    #[test]
    fn t005_pretty_print_declaration_preserved() {
        let input = r#"<?xml version="1.0"?><root/>"#;
        let result = pretty_print(input).unwrap();
        assert!(result.contains("<?xml version=\"1.0\"?>"));
    }

    #[test]
    fn t005_pretty_print_namespaces_preserved() {
        let input = r#"<ns:root xmlns:ns="http://ex.com"><ns:x/></ns:root>"#;
        let result = pretty_print(input).unwrap();
        assert!(result.contains(r#"xmlns:ns="http://ex.com""#));
        assert!(result.contains("ns:root"));
        assert!(result.contains("ns:x"));
    }

    #[test]
    fn t005_validate_error_line_column() {
        let result = validate("<root>\n  <child>\n  </wrong>\n</root>");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.line, 3);
        // The exact column may vary, but it should be positive
        assert!(err.column > 0);
        assert!(err.message.contains("wrong"));
    }

    #[test]
    fn t005_pretty_print_mixed_content_preserves_text() {
        // This is a key acceptance test: text in mixed nodes must be preserved
        let input = "<div>Hello <span>world</span> and <span>foo</span>.</div>";
        let result = pretty_print(input).unwrap();
        assert!(result.contains("Hello <span>world</span> and <span>foo</span>."));
    }

    #[test]
    fn t005_pretty_print_xml_space_preserve() {
        // xml:space="preserve" should keep content inlined
        let input = r#"<div xml:space="preserve">  spaced  <b>content</b>  </div>"#;
        let result = pretty_print(input).unwrap();
        assert!(result.contains("  spaced  "));
        assert!(result.contains("  </div>"));
    }

    #[test]
    fn t005_never_fetches_external_entities() {
        // The parser never resolves external entities (no network access).
        // DOCTYPE with external entities is rejected with a diagnostic
        // rather than being fetched. This is the safe behavior.
        let input = "<?xml version=\"1.0\"?><!DOCTYPE foo [<!ENTITY ext SYSTEM \"file:///etc/passwd\">]><root>&ext;</root>";
        let result = validate(input);
        assert!(result.is_err(), "external entity input should be rejected");
        let err = result.unwrap_err();
        // We expect an error, not a successful fetch of external resources
        assert!(
            err.message.contains("expected")
                || err.message.contains("name")
                || err.message.contains("element")
        );
    }

    #[test]
    fn t005_entity_references_preserved() {
        let input = "<root>&amp;&lt;&gt;&apos;&quot;</root>";
        let result = pretty_print(input).unwrap();
        assert_eq!(result.trim_end(), input);
        check_valid(input);
    }

    #[test]
    fn t005_empty_document() {
        // Empty input has no root element, so validation should fail
        let result = validate("");
        assert!(result.is_err());
        assert!(result.unwrap_err().message.contains("root element"));
    }

    #[test]
    fn t005_bom_preserved_indirectly() {
        // BOM should be accepted
        let input = "\u{feff}<?xml version=\"1.0\"?><root/>";
        let result = validate(input);
        assert!(result.is_ok());
    }

    #[test]
    fn t005_well_formed_with_inline_markup() {
        let xml = "<root><a x=\"1\"><b y=\"2\">text</b></a></root>";
        check_valid(xml);
    }

    #[test]
    fn t005_malformed_input_returned_unchanged() {
        // An XML that fails validation should be detected and not partially formatted
        let bad = "<root><unclosed>";
        let result = pretty_print(bad);
        assert!(result.is_err());
    }

    #[test]
    fn t005_diagnostic_display() {
        let d = Diagnostic {
            line: 5,
            column: 10,
            message: "test error".to_string(),
        };
        let s = format!("{}", d);
        assert_eq!(s, "test error at line 5, column 10");
    }

    #[test]
    fn t005_pi_preserved() {
        let input = "<?xml-stylesheet type=\"text/xsl\" href=\"style.xsl\"?><root/>";
        let result = validate(input);
        assert!(result.is_ok());
    }
}
