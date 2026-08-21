//! A span-tracking walker for JSON, and JSON with comments.
//!
//! JSON's grammar is small enough to own, and owning it is what guarantees the one property a
//! general-purpose parser would make us reconstruct: every selected string's span is the verbatim
//! range between its quotes, escapes and all. The walker never decodes a string — a `\u00e9` stays
//! four literal bytes the tokenizer later discards — so a fix splices into real source bytes.

use super::{PathStep, Select, ViewError, ViewFormat, emit_tree, line_col};
use cargo_spellotron_engine::{Segment, Span};

/// The deepest nesting the walker will descend, so a pathological document cannot overflow the
/// stack instead of being reported as the malformed input it is.
const MAX_DEPTH: usize = 256;

/// Selects values out of a JSON document into `out`.
///
/// # Errors
///
/// Returns a [`ViewError`] naming the position when `source` is not valid JSON.
pub(super) fn extract(selects: &[Select], source: &str, out: &mut Vec<Segment>) -> Result<(), ViewError> {
    let mut parser = Parser {
        source,
        bytes: source.as_bytes(),
        pos: 0,
        selects,
        out,
        path: Vec::new(),
    };

    parser.skip_trivia();
    parser.parse_value(0)?;
    parser.skip_trivia();

    if parser.pos != parser.bytes.len() {
        return Err(parser.error("unexpected trailing content"));
    }

    Ok(())
}

/// The mutable walk state over one document.
struct Parser<'a> {
    source: &'a str,
    bytes: &'a [u8],
    pos: usize,
    selects: &'a [Select],
    out: &'a mut Vec<Segment>,
    path: Vec<PathStep<'a>>,
}

impl Parser<'_> {
    /// Parses one value at the current position, emitting for any string it or its members select.
    fn parse_value(&mut self, depth: usize) -> Result<(), ViewError> {
        if depth > MAX_DEPTH {
            return Err(self.error("the document nests too deeply"));
        }

        self.skip_trivia();

        match self.bytes.get(self.pos) {
            Some(b'{') => self.parse_object(depth),
            Some(b'[') => self.parse_array(depth),
            Some(b'"') => {
                let (span, verbatim) = self.scan_string()?;
                emit_tree(self.selects, &self.path, span, verbatim, self.source, self.out);
                Ok(())
            }
            Some(b't') => self.expect_literal("true"),
            Some(b'f') => self.expect_literal("false"),
            Some(b'n') => self.expect_literal("null"),
            Some(b'-' | b'0'..=b'9') => {
                self.skip_number();
                Ok(())
            }
            Some(_) => Err(self.error("an unexpected character starts a value")),
            None => Err(self.error("a value is expected but the document ends")),
        }
    }

    /// Parses an object, pushing each member's key onto the path around its value.
    fn parse_object(&mut self, depth: usize) -> Result<(), ViewError> {
        self.pos += 1;
        self.skip_trivia();
        if self.eat(b'}') {
            return Ok(());
        }

        loop {
            self.skip_trivia();
            if self.bytes.get(self.pos) != Some(&b'"') {
                return Err(self.error("an object member name must be a string"));
            }
            let (key_span, _verbatim) = self.scan_string()?;
            let key = self.source.get(key_span.start..key_span.end).unwrap_or("");

            self.skip_trivia();
            if !self.eat(b':') {
                return Err(self.error("an object member needs a `:`"));
            }

            self.path.push(PathStep::Key(key));
            let result = self.parse_value(depth + 1);
            let _popped = self.path.pop();
            result?;

            self.skip_trivia();
            if self.eat(b',') {
                continue;
            }
            if self.eat(b'}') {
                return Ok(());
            }
            return Err(self.error("an object member is not followed by `,` or `}`"));
        }
    }

    /// Parses an array, pushing each element's index onto the path around its value.
    fn parse_array(&mut self, depth: usize) -> Result<(), ViewError> {
        self.pos += 1;
        self.skip_trivia();
        if self.eat(b']') {
            return Ok(());
        }

        let mut index = 0usize;
        loop {
            self.path.push(PathStep::Index(index));
            let result = self.parse_value(depth + 1);
            let _popped = self.path.pop();
            result?;

            self.skip_trivia();
            if self.eat(b',') {
                index += 1;
                continue;
            }
            if self.eat(b']') {
                return Ok(());
            }
            return Err(self.error("an array element is not followed by `,` or `]`"));
        }
    }

    /// Scans a string starting at the opening quote, returning its inner span and whether it is
    /// verbatim (free of escapes). Advances past the closing quote.
    fn scan_string(&mut self) -> Result<(Span, bool), ViewError> {
        let open = self.pos;
        self.pos += 1;
        let inner_start = self.pos;
        let mut verbatim = true;

        loop {
            match self.bytes.get(self.pos) {
                None => return Err(self.error_at(open, "a string is not terminated")),
                Some(b'"') => {
                    let span = Span::new(inner_start, self.pos);
                    self.pos += 1;
                    return Ok((span, verbatim));
                }
                Some(b'\\') => {
                    verbatim = false;
                    self.pos += 1;
                    if self.bytes.get(self.pos).is_none() {
                        return Err(self.error_at(open, "a string ends inside an escape"));
                    }
                    self.pos += 1;
                }
                Some(_) => self.pos += 1,
            }
        }
    }

    /// Skips a number token; its exact shape does not matter, only that it is not prose.
    fn skip_number(&mut self) {
        while let Some(&byte) = self.bytes.get(self.pos) {
            if matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    /// Consumes an expected keyword literal, or reports that the document is malformed.
    fn expect_literal(&mut self, literal: &str) -> Result<(), ViewError> {
        if self.source.get(self.pos..self.pos + literal.len()) == Some(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(self.error("an unexpected character starts a value"))
        }
    }

    /// Skips whitespace and JSONC line and block comments.
    fn skip_trivia(&mut self) {
        loop {
            match self.bytes.get(self.pos) {
                Some(b' ' | b'\t' | b'\r' | b'\n') => self.pos += 1,
                Some(b'/') => match self.bytes.get(self.pos + 1) {
                    Some(b'/') => self.skip_line_comment(),
                    Some(b'*') => self.skip_block_comment(),
                    _ => return,
                },
                _ => return,
            }
        }
    }

    /// Skips a `//` comment to the end of its line.
    fn skip_line_comment(&mut self) {
        self.pos += 2;
        while let Some(&byte) = self.bytes.get(self.pos) {
            if byte == b'\n' {
                break;
            }
            self.pos += 1;
        }
    }

    /// Skips a `/* */` comment, stopping at the end of input if it is unterminated.
    fn skip_block_comment(&mut self) {
        self.pos += 2;
        while let Some(&byte) = self.bytes.get(self.pos) {
            if byte == b'*' && self.bytes.get(self.pos + 1) == Some(&b'/') {
                self.pos += 2;
                return;
            }
            self.pos += 1;
        }
    }

    /// Consumes `byte` if it is next, reporting whether it was.
    fn eat(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.pos) == Some(&byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// A parse failure at the current position.
    fn error(&self, message: &str) -> ViewError {
        self.error_at(self.pos, message)
    }

    /// A parse failure at `pos`, carrying its line and column.
    fn error_at(&self, pos: usize, message: &str) -> ViewError {
        let (line, column) = line_col(self.source, pos);
        ViewError::new(ViewFormat::Json, format!("{message} at line {line} column {column}"))
    }
}

#[cfg(test)]
mod tests {
    use super::extract;
    use crate::views::Select;
    use cargo_spellotron_engine::{Segment, SegmentKind};

    fn run(source: &str, selects: &[Select]) -> Vec<Segment> {
        let mut out = Vec::new();
        extract(selects, source, &mut out).expect("valid json");
        out
    }

    fn texts(source: &str, selects: &[Select]) -> Vec<(SegmentKind, String)> {
        run(source, selects)
            .iter()
            .map(|segment| (segment.kind(), segment.text(source).expect("in bounds").to_owned()))
            .collect()
    }

    #[test]
    fn a_nested_wildcard_path_selects_every_operation_description() {
        let source = r#"{"paths":{"/pets":{"get":{"description":"list the pets"},"post":{"description":"add a pet"}}}}"#;
        let selects = vec![Select::for_test("paths.*.*.description", "prose", false, false)];

        assert_eq!(
            texts(source, &selects),
            vec![
                (SegmentKind::Prose, String::from("list the pets")),
                (SegmentKind::Prose, String::from("add a pet")),
            ]
        );
    }

    #[test]
    fn a_repeated_array_path_selects_each_element() {
        let source = r#"{"messages":[{"text":"first"},{"text":"second"}]}"#;
        let selects = vec![Select::for_test("messages[].text", "string", false, false)];

        assert_eq!(
            texts(source, &selects),
            vec![
                (SegmentKind::StringLiteral, String::from("first")),
                (SegmentKind::StringLiteral, String::from("second")),
            ]
        );
    }

    #[test]
    fn an_escaped_string_keeps_its_raw_span_so_a_fix_lands_in_the_source() {
        let source = r#"{"d":"caf\u00e9 wrold"}"#;
        let selects = vec![Select::for_test("d", "prose", false, false)];

        let segments = run(source, &selects);
        assert_eq!(segments.len(), 1);
        let span = segments[0].span();
        // The span is the verbatim bytes between the quotes, escapes and all.
        assert_eq!(span.slice(source), Some(r"caf\u00e9 wrold"));
        // `wrold` sits at its true source offset, ready for a byte-accurate fix.
        let at = source.find("wrold").expect("the typo is in the source");
        assert!(span.start <= at && at < span.end);
    }

    #[test]
    fn a_non_string_scalar_is_ignored() {
        let source = r#"{"count":42,"name":"widget"}"#;
        let selects = vec![
            Select::for_test("count", "string", false, false),
            Select::for_test("name", "string", false, false),
        ];

        assert_eq!(texts(source, &selects), vec![(SegmentKind::StringLiteral, String::from("widget"))]);
    }

    #[test]
    fn jsonc_comments_are_skipped() {
        let source = "{\n  // the name\n  \"name\": \"widget\" /* trailing */\n}";
        let selects = vec![Select::for_test("name", "string", false, false)];

        assert_eq!(texts(source, &selects), vec![(SegmentKind::StringLiteral, String::from("widget"))]);
    }

    #[test]
    fn only_values_are_selected_never_keys() {
        let source = r#"{"description":"a value"}"#;
        // A selector naming the key text still matches the value under it, never the key.
        let selects = vec![Select::for_test("description", "prose", false, false)];

        assert_eq!(texts(source, &selects), vec![(SegmentKind::Prose, String::from("a value"))]);
    }

    #[test]
    fn a_malformed_document_is_a_visible_failure() {
        let mut out = Vec::new();
        let error = extract(&[Select::for_test("a", "prose", false, false)], r#"{"a": }"#, &mut out).expect_err("malformed json fails");
        assert!(out.is_empty(), "no segments survive a failure");
        assert!(error.clone().into_message().contains("json"), "{}", error.into_message());
    }

    // --- T5: JSON production depth bound ---

    #[test]
    fn nesting_at_max_depth_is_accepted() {
        let depth = super::MAX_DEPTH;
        let open: String = (0..depth).map(|_| '[').collect();
        let value = "\"ok\"";
        let close: String = (0..depth).map(|_| ']').collect();
        let source = format!("{open}{value}{close}");
        let mut out = Vec::new();
        extract(&[], &source, &mut out).expect("MAX_DEPTH should be accepted");
    }

    #[test]
    fn nesting_beyond_max_depth_is_rejected() {
        let depth = super::MAX_DEPTH + 1;
        let open: String = (0..depth).map(|_| '[').collect();
        let value = "\"too deep\"";
        let close: String = (0..depth).map(|_| ']').collect();
        let source = format!("{open}{value}{close}");
        let mut out = Vec::new();
        let error = extract(&[], &source, &mut out).expect_err("MAX_DEPTH+1 must be rejected");
        assert!(error.into_message().contains("nests too deeply"), "expected depth error");
    }

    // --- T9: span invariants for JSON ---

    fn assert_span_invariants(source: &str, selects: &[Select]) {
        let mut out = Vec::new();
        let _ = extract(selects, source, &mut out);

        let mut previous_end = 0usize;
        for segment in &out {
            let span = segment.span();
            assert!(span.start <= span.end, "JSON: {span:?} runs backwards in: {source:?}");
            assert!(
                span.end <= source.len(),
                "JSON: {span:?} exceeds input length {} in: {source:?}",
                source.len()
            );
            assert!(
                source.is_char_boundary(span.start) && source.is_char_boundary(span.end),
                "JSON: {span:?} splits a character boundary in: {source:?}"
            );
            assert!(
                span.start >= previous_end,
                "JSON: {span:?} overlaps previous end {previous_end} in: {source:?}"
            );
            previous_end = span.end;
            assert!(
                segment.text(source).is_some(),
                "JSON: {span:?} does not slice the source in: {source:?}"
            );
        }
    }

    #[test]
    fn span_invariants_hold_for_multibyte_string_values() {
        let source = r#"{"title":"café résumé","desc":"naïve über"}"#;
        let selects = vec![
            Select::for_test("title", "prose", false, false),
            Select::for_test("desc", "prose", false, false),
        ];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_escaped_unicode_with_multibyte() {
        let source = r#"{"d":"caf\u00e9 wrold"}"#;
        let selects = vec![Select::for_test("d", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_nested_multibyte_arrays() {
        let source = r#"{"items":[{"text":"über"},{"text":"naïve café"}]}"#;
        let selects = vec![Select::for_test("items[].text", "string", false, false)];
        assert_span_invariants(source, &selects);
    }

    #[test]
    fn span_invariants_hold_for_emoji_content() {
        let source = r#"{"msg":"hello 🌍 world 🎉"}"#;
        let selects = vec![Select::for_test("msg", "prose", false, false)];
        assert_span_invariants(source, &selects);
    }
}
