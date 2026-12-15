use crate::Diagnostic;

/// Minify XML by removing non-significant whitespace in element-only content.
/// Preserves mixed content, `xml:space="preserve"`, CDATA, comments, declarations,
/// and namespaces. Never fetches external entities.
pub fn minify(input: &str) -> Result<String, Diagnostic> {
    let tree = super::XmlParser::new(input).parse_document()?;
    let mut output = String::new();
    super::format_nodes(&tree, &mut output, 0, false);
    Ok(output)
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
}
