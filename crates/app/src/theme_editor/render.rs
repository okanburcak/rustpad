//! T094 rendering of validated custom themes into GTK CSS and a
//! GtkSourceView style-scheme XML document.

use super::model::ThemeDefinition;

/// Build the application-level CSS for a validated custom theme. The rules
/// cover the editor surface, selection, gutter, search matches, diagnostics and
/// syntax token classes, matching the selectors used by the bundled themes.
pub fn render_editor_css(theme: &ThemeDefinition) -> String {
    let e = &theme.editor;
    let s = &theme.syntax;
    format!(
        "/* RustPad custom theme: editor colours */\n\
textview text {{\n  background-color: {bg};\n  color: {fg};\n  caret-color: {caret};\n  font-feature-settings: \"tnum\";\n}}\n\
textview textview:not(:selected) {{\n  background-color: transparent;\n}}\n\
textview gutter text {{\n  background-color: {gutter_bg};\n  color: {gutter_fg};\n  font-feature-settings: \"tnum\";\n}}\n\
textview .gutter {{\n  background-color: {gutter_bg};\n  border-right: 1px solid {gutter_fg};\n}}\n\
textview .gutter .current-line {{\n  background-color: {current_line};\n}}\n\
textview text selection,\ntextview text selection:focus {{\n  background-color: {sel_bg};\n  color: {sel_fg};\n}}\n\
textview text selection:not(:focus) {{\n  background-color: {sel_bg};\n  color: {sel_fg};\n}}\n\
textview text .source .comment,\ntextview text .comment {{\n  color: {comment};\n  font-style: italic;\n}}\n\
textview text .string {{\n  color: {string};\n}}\n\
textview text .keyword {{\n  color: {keyword};\n  font-weight: bold;\n}}\n\
textview text .type,\ntextview text .class {{\n  color: {ty};\n}}\n\
textview text .function,\ntextview text .builtin {{\n  color: {function};\n}}\n\
textview text .number {{\n  color: {number};\n}}\n\
textview text .constant {{\n  color: {constant};\n}}\n\
textview text .operator {{\n  color: {operator};\n}}\n\
textview text .preprocessor,\ntextview text .macro {{\n  color: {preprocessor};\n}}\n\
textview text .tag {{\n  color: {tag};\n}}\n\
textview text .attribute-name {{\n  color: {attribute};\n}}\n\
textview text .attribute-value {{\n  color: {string};\n}}\n\
textview text .variable {{\n  color: {variable};\n}}\n\
textview text .bracket-match {{\n  background-color: {current_line};\n  outline: 1px solid {keyword};\n}}\n\
textview text .search-match {{\n  background-color: {search_bg};\n  color: {search_fg};\n  border-radius: 2px;\n}}\n\
textview text .search-match.current-match {{\n  background-color: {current_search_bg};\n  color: {current_search_fg};\n  border-radius: 2px;\n}}\n\
textview text .diagnostic-error {{\n  text-decoration-line: underline;\n  text-decoration-style: wavy;\n  text-decoration-color: {error};\n}}\n\
textview text .diagnostic-warning {{\n  text-decoration-line: underline;\n  text-decoration-style: wavy;\n  text-decoration-color: {warning};\n}}\n\
textview text .diagnostic-info {{\n  text-decoration-line: underline;\n  text-decoration-color: {info};\n}}\n\
.rustpad-fold-marker {{\n  color: {gutter_fg};\n}}\n",
        bg = e.background,
        fg = e.foreground,
        caret = e.caret,
        gutter_bg = e.gutter_background,
        gutter_fg = e.gutter_foreground,
        current_line = e.current_line,
        sel_bg = e.selection_background,
        sel_fg = e.selection_foreground,
        comment = s.comment,
        string = s.string,
        keyword = s.keyword,
        ty = s.type_name,
        function = s.function,
        number = s.number,
        constant = s.constant,
        operator = s.operator,
        preprocessor = s.preprocessor,
        tag = s.tag,
        attribute = s.attribute,
        variable = s.variable,
        search_bg = e.search_background,
        search_fg = e.search_foreground,
        current_search_bg = e.current_search_background,
        current_search_fg = e.current_search_foreground,
        error = e.error,
        warning = e.warning,
        info = e.info,
    )
}

/// Build CSS scoped to one preview card class, so previewing a theme never
/// recolours open editors or other preview cards.
pub fn render_preview_css(theme: &ThemeDefinition, class: &str) -> String {
    let e = &theme.editor;
    let s = &theme.syntax;
    format!(
        "/* RustPad custom theme preview */\n\
.{class} {{\n  border: 1px solid {gutter_fg};\n  background-color: {bg};\n  color: {fg};\n}}\n\
.{class} label {{\n  color: {fg};\n}}\n\
.{class} textview text {{\n  background-color: {bg};\n  color: {fg};\n  caret-color: {caret};\n}}\n\
.{class} textview text selection {{\n  background-color: {sel_bg};\n  color: {sel_fg};\n}}\n\
.{class} textview .gutter {{\n  background-color: {gutter_bg};\n  border-right: 1px solid {gutter_fg};\n}}\n\
.{class} textview gutter text {{\n  background-color: {gutter_bg};\n  color: {gutter_fg};\n}}\n\
.{class} textview text .comment {{\n  color: {comment};\n  font-style: italic;\n}}\n\
.{class} textview text .string {{\n  color: {string};\n}}\n\
.{class} textview text .keyword {{\n  color: {keyword};\n  font-weight: bold;\n}}\n\
.{class} textview text .type {{\n  color: {ty};\n}}\n\
.{class} textview text .function {{\n  color: {function};\n}}\n\
.{class} textview text .number {{\n  color: {number};\n}}\n\
.{class} textview text .constant {{\n  color: {constant};\n}}\n\
.{class} textview text .operator {{\n  color: {operator};\n}}\n\
.{class} .preview-syntax {{\n  color: {keyword};\n}}\n\
.{class} .preview-string {{\n  color: {string};\n}}\n\
.{class} .preview-comment {{\n  color: {comment};\n}}\n\
.{class} textview text .search-match {{\n  background-color: {search_bg};\n  color: {search_fg};\n}}\n\
.{class} textview text .search-match.current-match {{\n  background-color: {current_search_bg};\n  color: {current_search_fg};\n}}\n",
        class = class,
        bg = e.background,
        fg = e.foreground,
        caret = e.caret,
        sel_bg = e.selection_background,
        sel_fg = e.selection_foreground,
        gutter_bg = e.gutter_background,
        gutter_fg = e.gutter_foreground,
        comment = s.comment,
        string = s.string,
        keyword = s.keyword,
        ty = s.type_name,
        function = s.function,
        number = s.number,
        constant = s.constant,
        operator = s.operator,
        search_bg = e.search_background,
        search_fg = e.search_foreground,
        current_search_bg = e.current_search_background,
        current_search_fg = e.current_search_foreground,
    )
}

/// Build a GtkSourceView style scheme XML document for a validated theme.
/// `scheme_id` must be unique in the scheme directory; [`ThemeDefinition::id`]
/// is kept as the exported identity instead.
pub fn render_scheme_xml(theme: &ThemeDefinition, scheme_id: &str) -> String {
    let e = &theme.editor;
    let s = &theme.syntax;
    let id = xml_escape(scheme_id);
    let name = xml_escape(&theme.name);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<style-scheme id=\"{id}\" name=\"{name}\" version=\"1.0\">\n\
  <style name=\"text\" foreground=\"{fg}\" background=\"{bg}\"/>\n\
  <style name=\"selection\" foreground=\"{sel_fg}\" background=\"{sel_bg}\"/>\n\
  <style name=\"cursor\" foreground=\"{caret}\"/>\n\
  <style name=\"current-line\" background=\"{current_line}\"/>\n\
  <style name=\"line-numbers\" foreground=\"{gutter_fg}\" background=\"{gutter_bg}\"/>\n\
  <style name=\"search-match\" foreground=\"{search_fg}\" background=\"{search_bg}\"/>\n\
  <style name=\"bracket-match\" foreground=\"{keyword}\" background=\"{current_line}\"/>\n\
  <style name=\"bracket-mismatch\" foreground=\"{error}\" background=\"{current_line}\"/>\n\
  <style name=\"draw-spaces\" foreground=\"{gutter_fg}\"/>\n\
  <style name=\"def:comment\" foreground=\"{comment}\" italic=\"true\"/>\n\
  <style name=\"def:string\" foreground=\"{string}\"/>\n\
  <style name=\"def:keyword\" foreground=\"{keyword}\" bold=\"true\"/>\n\
  <style name=\"def:statement\" foreground=\"{keyword}\"/>\n\
  <style name=\"def:type\" foreground=\"{ty}\"/>\n\
  <style name=\"def:function\" foreground=\"{function}\"/>\n\
  <style name=\"def:builtin\" foreground=\"{builtin}\"/>\n\
  <style name=\"def:number\" foreground=\"{number}\"/>\n\
  <style name=\"def:constant\" foreground=\"{constant}\"/>\n\
  <style name=\"def:boolean\" foreground=\"{constant}\"/>\n\
  <style name=\"def:operator\" foreground=\"{operator}\"/>\n\
  <style name=\"def:preprocessor\" foreground=\"{preprocessor}\"/>\n\
  <style name=\"def:tag\" foreground=\"{tag}\"/>\n\
  <style name=\"def:attribute-name\" foreground=\"{attribute}\"/>\n\
  <style name=\"def:attribute-value\" foreground=\"{string}\"/>\n\
  <style name=\"def:identifier\" foreground=\"{variable}\"/>\n\
</style-scheme>\n",
        id = id,
        name = name,
        fg = e.foreground,
        bg = e.background,
        sel_fg = e.selection_foreground,
        sel_bg = e.selection_background,
        caret = e.caret,
        current_line = e.current_line,
        gutter_fg = e.gutter_foreground,
        gutter_bg = e.gutter_background,
        search_fg = e.search_foreground,
        search_bg = e.search_background,
        keyword = s.keyword,
        error = e.error,
        comment = s.comment,
        string = s.string,
        ty = s.type_name,
        function = s.function,
        builtin = s.builtin,
        number = s.number,
        constant = s.constant,
        operator = s.operator,
        preprocessor = s.preprocessor,
        tag = s.tag,
        attribute = s.attribute,
        variable = s.variable,
    )
}

fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            ch => out.push(ch),
        }
    }
    out
}
