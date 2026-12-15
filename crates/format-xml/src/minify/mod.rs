//! Conservative XML minification.
//!
//! The minifier only removes *indentation*: whitespace-only text nodes that
//! contain a line break and sit directly inside an element whose content the
//! parser classified as element-only. Everything it cannot prove safe is
//! emitted byte-for-byte:
//!
//! * mixed content (any element with non-whitespace text or CDATA children),
//! * whitespace-only elements such as `<a>   </a>`,
//! * same-line whitespace between siblings (`<b>a</b> <i>b</i>`), which may be
//!   a visible inline boundary,
//! * subtrees under `xml:space="preserve"` (inherited by every descendant) and
//!   under any `xml:space` value other than exactly `default`,
//! * subtrees of whitespace-sensitive elements (`pre`, `textarea`, any prefix),
//! * comments, processing instructions, CDATA, entity references, BOMs and
//!   attribute/namespace spelling.
//!
//! Malformed input is reported through a [`Diagnostic`] and no output is
//! produced, so callers never see a partial rewrite. External entities are
//! never resolved.

use crate::{Diagnostic, XmlNode};

/// Local element names whose content is treated as whitespace sensitive even
/// when it looks element-only.
const WHITESPACE_SENSITIVE: &[&str] = &["pre", "textarea", "listing", "xmp", "plaintext"];

/// Minify XML by removing indentation in element-only content.
/// Preserves mixed content, `xml:space="preserve"`, CDATA, comments, declarations,
/// and namespaces. Never fetches external entities.
pub fn minify(input: &str) -> Result<String, Diagnostic> {
    let tree = super::XmlParser::new(input).parse_document()?;
    let mut output = String::with_capacity(input.len());
    emit_nodes(&tree, &mut output);
    // Defensive self-check: never hand back text that no longer parses.
    if let Err(inner) = super::validate(&output) {
        return Err(Diagnostic {
            line: 1,
            column: 1,
            message: format!(
                "internal minify error, document left unchanged: {}",
                inner.message
            ),
        });
    }
    Ok(output)
}

/// True when `text` consists only of XML whitespace characters.
pub(crate) fn is_xml_whitespace(text: &str) -> bool {
    text.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
}

/// True when a whitespace-only text node is indentation that may be dropped.
pub(crate) fn is_removable_indentation(text: &str) -> bool {
    !text.is_empty() && is_xml_whitespace(text) && text.contains(['\n', '\r'])
}

fn emit_nodes(nodes: &[XmlNode<'_>], out: &mut String) {
    for node in nodes {
        match node {
            XmlNode::Text(text) => {
                if !is_removable_indentation(text) {
                    out.push_str(text);
                }
            }
            XmlNode::Markup(raw) | XmlNode::CData(raw) => out.push_str(raw),
            XmlNode::Element {
                open,
                children,
                close,
            } => {
                out.push_str(open);
                if must_preserve_element(open) {
                    emit_verbatim(children, out);
                } else {
                    emit_nodes(children, out);
                }
                out.push_str(close);
            }
        }
    }
}

/// Reproduce nodes exactly as they appeared in the input.
pub(crate) fn emit_verbatim(nodes: &[XmlNode<'_>], out: &mut String) {
    for node in nodes {
        match node {
            XmlNode::Text(raw) | XmlNode::Markup(raw) | XmlNode::CData(raw) => out.push_str(raw),
            XmlNode::Element {
                open,
                children,
                close,
            } => {
                out.push_str(open);
                emit_verbatim(children, out);
                out.push_str(close);
            }
        }
    }
}

/// Decide from an element's start tag whether its content must be kept as is.
/// Anything the scanner does not fully understand counts as "must preserve".
pub(crate) fn must_preserve_element(open: &str) -> bool {
    let Some((name, attributes)) = scan_start_tag(open) else {
        return true;
    };
    let local = name.rsplit(':').next().unwrap_or(name);
    if WHITESPACE_SENSITIVE
        .iter()
        .any(|sensitive| local.eq_ignore_ascii_case(sensitive))
    {
        return true;
    }
    attributes
        .iter()
        .any(|(attr, value)| *attr == "xml:space" && *value != "default")
}

/// Split a start tag such as `<a:b x="1" y='2'>` into its name and raw
/// attribute values. Returns `None` when the tag does not have the expected shape.
pub(crate) fn scan_start_tag(open: &str) -> Option<(&str, Vec<(&str, &str)>)> {
    let body = open.strip_prefix('<')?.strip_suffix('>')?;
    let body = body.strip_suffix('/').unwrap_or(body);
    let is_ws = |c: char| matches!(c, ' ' | '\t' | '\r' | '\n');
    let name_end = body.find(is_ws).unwrap_or(body.len());
    let name = &body[..name_end];
    if name.is_empty() {
        return None;
    }
    let mut rest = &body[name_end..];
    let mut attributes = Vec::new();
    loop {
        rest = rest.trim_start_matches(is_ws);
        if rest.is_empty() {
            return Some((name, attributes));
        }
        let eq = rest.find('=')?;
        let attr = rest[..eq].trim_end_matches(is_ws);
        if attr.is_empty() || attr.contains(is_ws) {
            return None;
        }
        rest = rest[eq + 1..].trim_start_matches(is_ws);
        let quote = rest.chars().next().filter(|q| matches!(q, '"' | '\''))?;
        rest = &rest[1..];
        let close = rest.find(quote)?;
        attributes.push((attr, &rest[..close]));
        rest = &rest[close + 1..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t005_minify_preserves_significant_content() {
        let content = concat!(
            "<p lang='tr'>İyi <br/> günler &amp; 😊</p>",
            "<x xml:space='preserve'>  <y />\n</x>",
            "<blank>   </blank><?test ok?>"
        );
        let input = format!("\u{feff}<root>\r\n  {content}\r\n</root><!--end-->");
        let expected = format!("\u{feff}<root>{content}</root><!--end-->");
        assert_eq!(minify(&input).unwrap(), expected);
        let pretty = crate::pretty_print(&input).unwrap();
        assert_eq!(minify(&pretty).unwrap(), expected);
        assert_eq!(crate::pretty_print(&pretty).unwrap(), pretty);
    }

    #[test]
    fn t005_unicode_error_column() {
        let err = minify("<ö>😊ş</x>").unwrap_err();
        assert_eq!((err.line, err.column), (1, 6));
    }

    #[test]
    fn t005_minify_basic() {
        let input = "<root>\n  <child>\n    <grandchild/>\n  </child>\n</root>";
        let result = minify(input).unwrap();
        assert_eq!(result, "<root><child><grandchild/></child></root>");
    }

    #[test]
    fn t005_minify_mixed_preserved() {
        let input = "<p>Hello <b>world</b>!</p>";
        let result = minify(input).unwrap();
        assert!(result.contains("Hello <b>world</b>!"));
    }

    #[test]
    fn t005_minify_cdata_preserved() {
        let input = "<root><![CDATA[  spaced  ]]></root>";
        let result = minify(input).unwrap();
        assert!(result.contains("<![CDATA[  spaced  ]]>"));
    }

    #[test]
    fn t005_minify_comments_preserved() {
        let input = "<!-- comment --><root/>";
        let result = minify(input).unwrap();
        assert!(result.contains("<!-- comment -->"));
    }

    #[test]
    fn t005_minify_namespaces_preserved() {
        let input = r#"<ns:root xmlns:ns="http://ex.com"><ns:x/></ns:root>"#;
        let result = minify(input).unwrap();
        assert!(result.contains(r#"xmlns:ns="http://ex.com""#));
        assert!(result.contains("ns:root"));
    }

    #[test]
    fn t005_minify_malformed() {
        let result = minify("<root><unclosed>");
        assert!(result.is_err());
    }

    #[test]
    fn t005_minify_self_closing() {
        let input = "<root>\n  <empty/>\n</root>";
        let result = minify(input).unwrap();
        assert!(result.contains("<empty/>"));
    }

    // ------------------------------------------------------------------
    // T011: conservative minification
    // ------------------------------------------------------------------

    #[test]
    fn t011_inline_element_boundary_space_is_kept() {
        let inline = "<p><b>a</b> <i>b</i>\t<u>c</u></p>";
        assert_eq!(minify(inline).unwrap(), inline);

        let nested = format!("<doc>\n  {inline}\n</doc>");
        assert_eq!(minify(&nested).unwrap(), format!("<doc>{inline}</doc>"));

        // Same-line spaces between block-looking children are kept as well.
        let spaced = "<r> <a/> <b/> </r>";
        assert_eq!(minify(spaced).unwrap(), spaced);
    }

    #[test]
    fn t011_mixed_content_is_verbatim() {
        let input = "<doc>\n  <p>\n    Hello <b>  big </b>\n    world\n  </p>\n</doc>";
        assert_eq!(
            minify(input).unwrap(),
            "<doc><p>\n    Hello <b>  big </b>\n    world\n  </p></doc>"
        );
    }

    #[test]
    fn t011_whitespace_only_text_nodes_are_kept() {
        let input = "<r>\n  <blank>   </blank>\n  <nl>\n</nl>\n  <tab>\t</tab>\n</r>";
        assert_eq!(
            minify(input).unwrap(),
            "<r><blank>   </blank><nl>\n</nl><tab>\t</tab></r>"
        );
    }

    #[test]
    fn t011_inherited_xml_space_preserve_protects_descendants() {
        let protected = concat!(
            "<r xml:space=\"preserve\">\n",
            "  <a>\n",
            "    <b xml:space=\"default\">\n      <c/>\n    </b>\n",
            "  </a>\n",
            "</r>"
        );
        let input = format!("<doc>\n  {protected}\n  <c>\n    <d/>\n  </c>\n</doc>");
        assert_eq!(
            minify(&input).unwrap(),
            format!("<doc>{protected}<c><d/></c></doc>")
        );
    }

    #[test]
    fn t011_xml_space_default_still_compacts() {
        let input = "<r xml:space='default'>\n  <a>\n    <b/>\n  </a>\n</r>";
        assert_eq!(
            minify(input).unwrap(),
            "<r xml:space='default'><a><b/></a></r>"
        );
    }

    #[test]
    fn t011_unrecognised_xml_space_value_is_preserved() {
        let input = "<r>\n  <a xml:space=' preserve'>\n    <b/>\n  </a>\n</r>";
        assert_eq!(
            minify(input).unwrap(),
            "<r><a xml:space=' preserve'>\n    <b/>\n  </a></r>"
        );
    }

    #[test]
    fn t011_whitespace_sensitive_elements_are_preserved() {
        let input =
            "<html>\n  <h:pre>\n    <b>x</b>\n  </h:pre>\n  <div>\n    <br/>\n  </div>\n</html>";
        assert_eq!(
            minify(input).unwrap(),
            "<html><h:pre>\n    <b>x</b>\n  </h:pre><div><br/></div></html>"
        );
    }

    #[test]
    fn t011_cdata_is_kept_exactly() {
        let direct = "<r>\n  <![CDATA[  <x> & y  ]]>\n</r>";
        assert_eq!(minify(direct).unwrap(), direct);

        let nested = "<r>\n  <a><![CDATA[ ]]></a>\n  <b>\n    <![CDATA[\n]]>\n  </b>\n</r>";
        assert_eq!(
            minify(nested).unwrap(),
            "<r><a><![CDATA[ ]]></a><b>\n    <![CDATA[\n]]>\n  </b></r>"
        );
    }

    #[test]
    fn t011_comments_and_instructions_are_kept() {
        let input = "<?xml version=\"1.0\"?>\n<!-- head  -->\n<r>\n  <!--  keep   me  -->\n  <?pi  data ?>\n  <a/>\n</r>\n<!-- tail -->\n";
        assert_eq!(
            minify(input).unwrap(),
            "<?xml version=\"1.0\"?><!-- head  --><r><!--  keep   me  --><?pi  data ?><a/></r><!-- tail -->"
        );
    }

    #[test]
    fn t011_namespace_prefixes_are_kept() {
        let input = concat!(
            "<x:r xmlns:x=\"urn:x\" xmlns:y='urn:y'>\n",
            "  <y:a y:attr=\"1  2\"/>\n",
            "  <x:b>\n    <y:c xmlns=\"urn:d\"/>\n  </x:b>\n",
            "</x:r>"
        );
        assert_eq!(
            minify(input).unwrap(),
            "<x:r xmlns:x=\"urn:x\" xmlns:y='urn:y'><y:a y:attr=\"1  2\"/><x:b><y:c xmlns=\"urn:d\"/></x:b></x:r>"
        );
    }

    #[test]
    fn t011_crlf_indentation_and_idempotence() {
        let input = "<r>\r\n\t<a>\r\n\t\t<b>t</b>\r\n\t</a>\r\n</r>\r\n";
        let once = minify(input).unwrap();
        assert_eq!(once, "<r><a><b>t</b></a></r>");
        assert_eq!(minify(&once).unwrap(), once);
    }

    #[test]
    fn t011_entities_in_text_and_attributes_are_kept() {
        let input = "<r>\n  <a v=\"&quot;&#x20;\">&#32;</a>\n  <b>&amp;</b>\n</r>";
        assert_eq!(
            minify(input).unwrap(),
            "<r><a v=\"&quot;&#x20;\">&#32;</a><b>&amp;</b></r>"
        );
    }

    #[test]
    fn t011_mismatched_closing_tag_reports_location() {
        let err = minify("<root>\n  <item>\n    <x/>\n  </itme>\n</root>").unwrap_err();
        assert_eq!((err.line, err.column), (4, 3));
        assert!(err.message.contains("itme"), "{}", err.message);
    }

    #[test]
    fn t011_unterminated_closing_tag_reports_location() {
        let err = minify("<r><a></a </r>").unwrap_err();
        assert_eq!((err.line, err.column), (1, 11));

        let err = minify("<root>\n  <a>\n  </a\n</root>").unwrap_err();
        assert_eq!((err.line, err.column), (4, 1));
    }

    #[test]
    fn t011_scan_start_tag_handles_quotes_and_rejects_garbage() {
        let (name, attrs) = scan_start_tag("<p:q a = '1>2' xml:space=\"preserve\"/>").unwrap();
        assert_eq!(name, "p:q");
        assert_eq!(attrs, vec![("a", "1>2"), ("xml:space", "preserve")]);
        assert!(scan_start_tag("<p a>").is_none());
        assert!(must_preserve_element("<p a>"));
        assert!(!must_preserve_element("<p xml:space='default'>"));
        assert!(is_removable_indentation("\n  "));
        assert!(!is_removable_indentation("  "));
        assert!(!is_removable_indentation("\u{a0}\n"));
    }
}
