#![cfg_attr(coverage_nightly, coverage(off))]

use crate::segment::{Segment, SegmentKind};
use crate::syntax::{StringSyntax, Syntax};
use cargo_spellotron_text::Span;
use memchr::{memchr, memchr2, memchr3};

/// Finds every run of checkable text in `source` in a single linear pass.
pub(crate) fn scan(syntax: &Syntax, source: &str, out: &mut Vec<Segment>) {
    let first = out.len();

    scan_syntax(syntax, source, out);
    drop_fenced_comments(syntax, source, out, first);
}

/// Finds every run of checkable text, before fenced code blocks are taken back out.
fn scan_syntax(syntax: &Syntax, source: &str, out: &mut Vec<Segment>) {
    if syntax.markdown {
        scan_markdown(source, out);
        return;
    }

    if syntax.prose {
        push_trimmed(source, 0, source.len(), SegmentKind::Prose, out);
        return;
    }

    // Precompute marker-starting bytes for fast skipping.
    let marker_bytes = marker_start_bytes(syntax);
    let source_bytes = source.as_bytes();

    let mut at = 0usize;

    while at < source_bytes.len() {
        let rest = match source.get(at..) {
            Some(r) if !r.is_empty() => r,
            _ => break,
        };

        // Longest marker wins so a prefix marker doesn't shadow a longer one.
        let block = first_pair_match(rest, syntax.doc_block, SegmentKind::DocComment)
            .map_or_else(|| first_pair_match(rest, syntax.block, SegmentKind::Comment), Some);
        let block_length = block.as_ref().map_or(0, |(open, _, _)| open.len());

        let consumed = if block_length > line_marker(syntax, rest) {
            let (open, close, kind) = block.expect("a positive block marker length has a matching delimiter");
            Some(scan_block_comment(syntax, source, at, open, close, kind, out))
        } else {
            scan_line_comment(syntax, source, at, rest, out)
        };

        let consumed = consumed.or_else(|| scan_string(syntax, source, at, rest, out));
        let consumed = consumed.or_else(|| scan_declaration(syntax, source, at, rest, out));

        at = match consumed {
            Some(next) if next > at => next,
            // Nothing matched; skip to the next possible marker byte.
            _ => {
                let next = at.saturating_add(rest.chars().next().map_or(1, char::len_utf8));
                skip_to_marker(source_bytes, next, &marker_bytes)
            }
        };
    }
}

/// Builds a 256-byte lookup table whose entries are `true` for every byte that can be the
/// first byte of a comment, string, or declaration marker in this syntax.
fn marker_start_bytes(syntax: &Syntax) -> [bool; 256] {
    let mut table = [false; 256];
    for &(open, _) in syntax.doc_block.iter().chain(syntax.block) {
        if let Some(&b) = open.as_bytes().first() {
            table[b as usize] = true;
        }
    }
    for &marker in syntax.doc_line.iter().chain(syntax.line) {
        if let Some(&b) = marker.as_bytes().first() {
            table[b as usize] = true;
        }
    }
    for form in syntax.strings {
        if let Some(&b) = form.open.as_bytes().first() {
            table[b as usize] = true;
        }
    }
    for &keyword in syntax.declarations {
        if let Some(&b) = keyword.as_bytes().first() {
            table[b as usize] = true;
        }
    }
    table
}

/// Advances `from` to the first byte in `source_bytes` that appears in `table`, or to the end.
fn skip_to_marker(source_bytes: &[u8], from: usize, table: &[bool; 256]) -> usize {
    if from >= source_bytes.len() {
        return source_bytes.len();
    }
    source_bytes[from..]
        .iter()
        .position(|b| table[*b as usize])
        .map_or(source_bytes.len(), |p| from + p)
}

/// The length of the longest line comment marker `rest` starts with, or zero.
fn line_marker(syntax: &Syntax, rest: &str) -> usize {
    longest(rest, syntax.doc_line.iter().chain(syntax.line).copied())
}

/// The length of the longest of `markers` that `rest` starts with, or zero for none.
fn longest(rest: &str, markers: impl Iterator<Item = &'static str>) -> usize {
    markers
        .filter(|marker| rest.starts_with(marker))
        .map(str::len)
        .max()
        .unwrap_or_default()
}

/// Consumes a line comment starting at `at`, if one does.
fn scan_line_comment(syntax: &Syntax, source: &str, at: usize, rest: &str, out: &mut Vec<Segment>) -> Option<usize> {
    let (marker, kind) =
        first_match(rest, syntax.doc_line, SegmentKind::DocComment).or_else(|| first_match(rest, syntax.line, SegmentKind::Comment))?;

    let start = at.saturating_add(marker.len());
    let end = source.get(start..).map_or(source.len(), |tail| {
        tail.find('\n').map_or(source.len(), |offset| start.saturating_add(offset))
    });

    push_trimmed(source, start, end, kind, out);

    Some(end)
}

/// Consumes a block comment starting at `at`, if one does.
fn scan_block_comment(
    syntax: &Syntax,
    source: &str,
    at: usize,
    open: &str,
    close: &str,
    kind: SegmentKind,
    out: &mut Vec<Segment>,
) -> usize {
    let start = at.saturating_add(open.len());
    let (end, after) = find_block_end(source, start, open, close, syntax.nested_blocks);

    push_trimmed(source, start, end, kind, out);

    after
}

/// Finds where a block comment's text ends and where scanning resumes; unterminated blocks run to EOF.
fn find_block_end(source: &str, start: usize, open: &str, close: &str, nested: bool) -> (usize, usize) {
    let mut depth = 1usize;
    let mut at = start;

    while at < source.len() {
        let rest = source.get(at..).unwrap_or(source);

        if rest.starts_with(close) {
            depth = depth.saturating_sub(1);

            if depth == 0 {
                return (at, at.saturating_add(close.len()));
            }

            at = at.saturating_add(close.len());
            continue;
        }

        if nested && rest.starts_with(open) {
            depth = depth.saturating_add(1);
            at = at.saturating_add(open.len());
            continue;
        }

        at = at.saturating_add(rest.chars().next().map_or(1, char::len_utf8));
    }

    (source.len(), source.len())
}

/// Consumes a string literal starting at `at`, if one does.
fn scan_string(syntax: &Syntax, source: &str, at: usize, rest: &str, out: &mut Vec<Segment>) -> Option<usize> {
    let form = syntax.strings.iter().find(|form| rest.starts_with(form.open))?;

    let start = at.saturating_add(form.open.len());
    let Some((end, after)) = find_string_end(source, start, form) else {
        // Unterminated: resume after the opener to avoid skipping the rest of the file.
        return Some(start);
    };

    let kind = if form.documentation {
        SegmentKind::DocComment
    } else {
        SegmentKind::StringLiteral
    };

    push_trimmed(source, start, end, kind, out);

    Some(after)
}

/// Finds where a string literal's text ends and where scanning resumes, or `None` if it never ends.
#[cfg_attr(coverage_nightly, coverage(off))]
fn find_string_end(source: &str, start: usize, form: &StringSyntax) -> Option<(usize, usize)> {
    let mut at = start;

    while at < source.len() {
        let mut rest = source.get(at..)?;

        if form.close.len() == 1 && form.close.is_ascii() && form.escape.is_none_or(|escape| escape.is_ascii()) {
            let close = form.close.as_bytes()[0];
            let escape = form
                .escape
                .map(|escape| u8::try_from(escape).expect("an ASCII escape fits in one byte"));
            let found = match (escape, form.multiline) {
                (Some(escape), true) => memchr2(close, escape, rest.as_bytes()),
                (Some(escape), false) => memchr3(close, escape, b'\n', rest.as_bytes()),
                (None, true) => memchr(close, rest.as_bytes()),
                (None, false) => memchr2(close, b'\n', rest.as_bytes()),
            }?;
            at = at.saturating_add(found);
            rest = source.get(at..)?;
        }

        if rest.starts_with(form.close) {
            return Some((at, at.saturating_add(form.close.len())));
        }

        let c = rest.chars().next()?;

        if !form.multiline && c == '\n' {
            return None;
        }

        let width = if form.escape == Some(c) {
            // Skip the escape and whatever it quotes, so that `\"` does not end the literal.
            let escaped = rest.chars().nth(1).map_or(0, char::len_utf8);
            c.len_utf8().saturating_add(escaped)
        } else {
            c.len_utf8()
        };

        at = at.saturating_add(width);
    }

    None
}

/// Consumes a declaration keyword and the name it introduces, if one starts at `at`.
fn scan_declaration(syntax: &Syntax, source: &str, at: usize, rest: &str, out: &mut Vec<Segment>) -> Option<usize> {
    if !at_word_start(source, at) {
        return None;
    }

    let mut cursor = at.saturating_add(keyword_at(syntax.declarations, rest)?);

    // A declaration may be several words before its name: `let mut count` in Rust, `typedef
    // struct Node` in C. Each of those words is either another declaration keyword or a listed
    // modifier, and the first word that is neither is the name.
    loop {
        let (start, word) = next_word(source, cursor)?;

        if syntax.declarations.contains(&word) || syntax.declaration_modifiers.contains(&word) {
            cursor = start.saturating_add(word.len());
            continue;
        }

        let end = start.saturating_add(word.len());

        // Skip placeholders like `_` or `_1`.
        if word.chars().any(char::is_alphabetic) {
            out.push(Segment::new(SegmentKind::Identifier, Span::new(start, end)));
        }

        return Some(end);
    }
}

/// Whether `at` is the start of a word (not the middle of a name).
fn at_word_start(source: &str, at: usize) -> bool {
    source
        .get(..at)
        .and_then(|head| head.chars().next_back())
        .is_none_or(|c| !continues_a_name(c))
}

/// The length of the declaration keyword `rest` begins with, if it begins with one.
fn keyword_at(keywords: &[&str], rest: &str) -> Option<usize> {
    keywords
        .iter()
        .find(|keyword| {
            rest.strip_prefix(**keyword)
                .is_some_and(|tail| tail.chars().next().is_none_or(|c| !continues_a_name(c)))
        })
        .map(|keyword| keyword.len())
}

/// The next name-shaped word at or after `from`, separated only by whitespace.
#[cfg_attr(coverage_nightly, coverage(off))]
fn next_word(source: &str, from: usize) -> Option<(usize, &str)> {
    let rest = source.get(from..)?;
    let start = from.saturating_add(rest.len().saturating_sub(rest.trim_start().len()));

    let tail = source.get(start..)?;
    let word = tail.get(..tail.find(|c: char| !continues_a_name(c)).unwrap_or(tail.len()))?;

    word.chars().next().is_some_and(starts_a_name).then_some((start, word))
}

/// Whether `character` may appear inside a name.
fn continues_a_name(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Whether `character` may begin a name.
fn starts_a_name(character: char) -> bool {
    character.is_alphabetic() || character == '_'
}

/// The first marker in `markers` that `rest` starts with, paired with `kind`.
fn first_match<'a>(rest: &str, markers: &'a [&'a str], kind: SegmentKind) -> Option<(&'a str, SegmentKind)> {
    markers
        .iter()
        .find(|marker| rest.starts_with(*marker))
        .map(|marker| (*marker, kind))
}

/// The first delimiter pair in `pairs` whose opener `rest` starts with, paired with `kind`.
fn first_pair_match<'a>(rest: &str, pairs: &'a [(&'a str, &'a str)], kind: SegmentKind) -> Option<(&'a str, &'a str, SegmentKind)> {
    pairs
        .iter()
        .find(|&&(open, _)| rest.starts_with(open))
        .map(|&(open, close)| (open, close, kind))
}

/// Records `source[start..end]` trimmed of surrounding whitespace, skipping empty results.
fn push_trimmed(source: &str, start: usize, end: usize, kind: SegmentKind, out: &mut Vec<Segment>) {
    let text = source.get(start..end).unwrap_or_default();

    let trimmed = text.trim();

    if trimmed.is_empty() {
        return;
    }

    let leading = text.len().saturating_sub(text.trim_start().len());
    let from = start.saturating_add(leading);

    out.push(Segment::new(kind, Span::new(from, from.saturating_add(trimmed.len()))));
}

/// Finds the prose in a Markdown document, skipping fenced blocks, indented code, inline code, and link destinations.
fn scan_markdown(source: &str, out: &mut Vec<Segment>) {
    let mut state = Markdown::default();
    let mut at = 0usize;

    for line in source.split_inclusive('\n') {
        if state.admits(line) {
            scan_markdown_line(source, at, line, out);
        }

        at = at.saturating_add(line.len());
    }
}

/// State the Markdown scanner carries between lines.
#[derive(Debug)]
struct Markdown {
    fenced: Option<Fence>,
    indented: bool,
    in_list: bool,

    /// Whether the previous line was blank. True at the start, so a document may open with a code
    /// block.
    after_blank: bool,
}

impl Default for Markdown {
    fn default() -> Self {
        Self {
            fenced: None,
            indented: false,
            in_list: false,
            after_blank: true,
        }
    }
}

impl Markdown {
    /// Advances over `line` and says whether it holds prose.
    fn admits(&mut self, line: &str) -> bool {
        let trimmed = line.trim();

        if let Some(open) = self.fenced {
            if closes_fence(trimmed, open) {
                self.fenced = None;
            }

            self.indented = false;
            self.after_blank = false;

            return false;
        }

        if let Some(open) = fence_at(trimmed) {
            self.fenced = Some(open);
            self.indented = false;
            self.after_blank = false;

            return false;
        }

        if trimmed.is_empty() {
            // A blank line does not close an indented block — one may hold blank lines — but it
            // does open the position where the next one may start.
            self.after_blank = true;

            return false;
        }

        let width = indent_width(line);

        if width >= INDENTED_CODE && (self.indented || (self.after_blank && !self.in_list)) {
            self.indented = true;
        } else {
            self.indented = false;

            if width < INDENTED_CODE {
                // A list stays open across its own indented continuation lines, and closes at the
                // next line at the left margin that is not itself a bullet.
                self.in_list = starts_a_list_item(trimmed) || (self.in_list && width > 0);
            }
        }

        self.after_blank = false;

        !self.indented
    }
}

/// A Markdown fence's delimiter and the length of its opening run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fence {
    delimiter: char,
    length: usize,
}

/// A fence opening at the start of `text`.
fn fence_at(text: &str) -> Option<Fence> {
    let delimiter = text.chars().next()?;

    if delimiter != '`' && delimiter != '~' {
        return None;
    }

    let length = delimiter_run(text, delimiter);

    (length >= 3).then_some(Fence { delimiter, length })
}

/// Whether `text` closes `open`.
fn closes_fence(text: &str, open: Fence) -> bool {
    let length = delimiter_run(text, open.delimiter);

    length >= open.length && matches!(text.get(length..), Some(tail) if tail.trim_ascii().is_empty())
}

fn delimiter_run(text: &str, delimiter: char) -> usize {
    let mut length = 0;

    for character in text.chars() {
        if character != delimiter {
            break;
        }
        length += 1;
    }

    length
}

/// The indent, in columns, at which a line becomes an indented code block.
const INDENTED_CODE: usize = 4;

/// The width of a line's indent, counting a tab as a full indent of its own.
fn indent_width(line: &str) -> usize {
    let mut width = 0;

    for character in line.chars() {
        match character {
            '\t' => width += INDENTED_CODE,
            ' ' => width += 1,
            _ => break,
        }
    }

    width
}

/// Whether `trimmed` opens a list item.
fn starts_a_list_item(trimmed: &str) -> bool {
    let bulleted = matches!(
        trimmed.strip_prefix(['-', '*', '+']),
        Some(rest) if rest.is_empty() || rest.starts_with(' ')
    );

    let digits = trimmed.trim_start_matches(is_ascii_digit);

    bulleted || (digits.len() < trimmed.len() && (digits.starts_with(". ") || digits.starts_with(") ")))
}

const fn is_ascii_digit(character: char) -> bool {
    character.is_ascii_digit()
}

/// Removes fenced code blocks from comment segments, including the fence markers.
fn drop_fenced_comments(syntax: &Syntax, source: &str, out: &mut Vec<Segment>, first: usize) {
    let mut fenced = None;
    let mut previous: Option<Segment> = None;
    let mut write = first;

    for read in first..out.len() {
        let segment = out[read];
        let text = segment.text(source).unwrap_or_default();
        let one_line = segment.kind() != SegmentKind::Prose && !text.contains('\n');

        if !one_line || !adjacent(syntax, source, previous.as_ref(), &segment) {
            fenced = None;
        }

        previous = Some(segment);

        let remove = if !one_line {
            false
        } else if let Some(open) = fenced {
            if closes_fence(text, open) {
                fenced = None;
            }
            true
        } else if let Some(open) = fence_at(text) {
            fenced = Some(open);
            true
        } else {
            false
        };

        if !remove {
            out[write] = segment;
            write = write.saturating_add(1);
        }
    }

    out.truncate(write);
}

/// Whether `segment` continues the comment `previous` began, rather than starting a new one.
fn adjacent(syntax: &Syntax, source: &str, previous: Option<&Segment>, segment: &Segment) -> bool {
    let Some(previous) = previous else {
        return false;
    };

    if previous.kind() != segment.kind() && !continues_across_kinds(syntax, previous.kind(), segment.kind()) {
        return false;
    }

    let between = source.get(previous.span().end..segment.span().start).unwrap_or_default();

    // Anything with a letter or a digit in it is code, not the leftovers of a comment marker.
    if between.chars().any(char::is_alphanumeric) {
        return false;
    }

    // A blank line between comments ends the run.
    let Some((_first, after_first)) = between.split_once('\n') else {
        return true;
    };
    let Some((interior, _last)) = after_first.rsplit_once('\n') else {
        return true;
    };

    for line in interior.split('\n') {
        if line.trim().is_empty() {
            return false;
        }
    }

    true
}

/// Whether a comment of `previous` kind and one of `next` kind can belong to the same run.
const fn continues_across_kinds(syntax: &Syntax, previous: SegmentKind, next: SegmentKind) -> bool {
    syntax.mixed_comment_runs
        && matches!(previous, SegmentKind::Comment | SegmentKind::DocComment)
        && matches!(next, SegmentKind::Comment | SegmentKind::DocComment)
}

/// Records the prose runs in one Markdown line, skipping code spans and link destinations.
fn scan_markdown_line(source: &str, base: usize, line: &str, out: &mut Vec<Segment>) {
    let mut run_start = 0usize;
    let mut at = 0usize;

    while let Some(rest) = line.get(at..) {
        if rest.is_empty() {
            break;
        }

        let skip_to = if rest.starts_with('`') {
            let delimiter_length = rest.chars().take_while(|&character| character == '`').count();
            matching_backtick_run(rest, delimiter_length).map(|offset| at.saturating_add(offset).saturating_add(delimiter_length))
        } else if rest.starts_with("](") {
            rest.find(')').map(|offset| at.saturating_add(offset).saturating_add(1))
        } else {
            None
        };

        if let Some(resume) = skip_to {
            push_trimmed(
                source,
                base.saturating_add(run_start),
                base.saturating_add(at),
                SegmentKind::Prose,
                out,
            );
            run_start = resume;
            at = resume;
            continue;
        }

        at = at.saturating_add(rest.chars().next().map_or(1, char::len_utf8));
    }

    push_trimmed(
        source,
        base.saturating_add(run_start),
        base.saturating_add(line.len()),
        SegmentKind::Prose,
        out,
    );
}

/// The byte offset of the next backtick run exactly `length` characters long.
#[cfg_attr(coverage_nightly, coverage(off))]
fn matching_backtick_run(text: &str, length: usize) -> Option<usize> {
    let mut at = length;

    loop {
        let rest = text.get(at..)?;
        let offset = rest.find('`')?;
        at = at.saturating_add(offset);

        let run = text.get(at..)?.chars().take_while(|&character| character == '`').count();

        if run == length {
            return Some(at);
        }

        at = at.saturating_add(run);
    }
}

#[cfg(test)]
mod tests {
    // This crate is otherwise tested through `tests/`, against the promise it makes to a caller.
    // These few live here because they are the failure modes of private guards: each guard exists
    // so that an offset a caller got wrong degrades quietly instead of panicking in the middle of
    // a file, and every public input keeps the invariant the guard defends, so nothing from
    // outside can ever ask what happens when it is broken.

    use super::{
        Fence, closes_fence, delimiter_run, find_block_end, find_string_end, matching_backtick_run, next_word, push_trimmed, scan,
        starts_a_list_item,
    };
    use crate::segment::SegmentKind;
    use crate::syntax::{StringSyntax, Syntax};

    #[test]
    fn a_block_comment_searched_from_inside_a_character_is_treated_as_unterminated() {
        // The closer is right there in the source, and the search still must not find it: an
        // offset that splits a character cannot be sliced from, so the only honest answer is the
        // one given for a comment whose end never arrives.
        let source = "\u{e9}*/";

        let (end, after) = find_block_end(source, 1, "/*", "*/", false);

        assert_eq!(end, source.len());
        assert_eq!(after, source.len());
    }

    #[test]
    fn a_non_escaping_single_line_string_stops_at_its_delimiter_or_newline() {
        let form = StringSyntax {
            open: "'",
            close: "'",
            escape: None,
            multiline: false,
            documentation: false,
        };

        assert_eq!(find_string_end("'closed'\nafter", 1, &form), Some((7, 8)));
        assert_eq!(find_string_end("'unterminated\nafter", 1, &form), None);
        assert_eq!(find_string_end("\u{e9}", 1, &form), None);
        assert_eq!(find_string_end("", 0, &form), None);
    }

    #[test]
    fn a_segment_whose_bounds_cannot_be_sliced_is_dropped_rather_than_recorded() {
        let mut out = Vec::new();

        // Backwards, and then a range that splits a character. Neither names any text, so neither
        // can become a segment.
        push_trimmed("hello", 4, 1, SegmentKind::Comment, &mut out);
        push_trimmed("h\u{e9}llo", 0, 2, SegmentKind::Comment, &mut out);

        assert!(out.is_empty());
    }

    #[test]
    fn an_unclosed_backtick_run_has_no_match() {
        assert_eq!(matching_backtick_run("`code `` still open", 1), None);
        assert_eq!(matching_backtick_run("`", 2), None);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fence_delimiters_require_a_long_clean_closing_run() {
        let open = Fence { delimiter: '`', length: 3 };

        assert_eq!(delimiter_run("```` trailing", '`'), 4);
        assert!(closes_fence("```   ", open));
        assert!(!closes_fence("``", open));
        assert!(!closes_fence("``` trailing", open));
    }

    #[test]
    fn invalid_word_offsets_and_parenthesized_lists_are_handled() {
        assert_eq!(next_word("text", 99), None);
        assert_eq!(next_word("  word", 0), Some((2, "word")));
        assert!(starts_a_list_item("1) item"));
    }

    #[test]
    fn the_private_scanner_entrypoint_handles_code_and_markdown_in_unit_tests() {
        let mut segments = Vec::new();

        scan(
            &Syntax::RUST,
            "/// documentation\n/** block documentation */\n/* ordinary comment */\nlet someName = \"text\";\n",
            &mut segments,
        );
        scan(
            &Syntax::MARKDOWN,
            "# Heading\n\n1) prose with `code` and [an unfinished link](destination\n",
            &mut segments,
        );

        assert!(!segments.is_empty());
    }
}
