use crate::{Span, Word};
use core::iter;
use memchr::memchr;
use unicode_segmentation::UnicodeSegmentation;

/// Splits text into the words a dictionary can be asked about.
///
/// This is where a code spell checker earns or loses its reputation, because the dictionary is
/// blameless: it will faithfully report that `getUserId`, `https://example.com/foo`, and `0xdeadbeef`
/// are not words. Everything that makes checking source code tolerable happens here, in two moves.
///
/// **Chunks that are not prose are dropped whole.** A run of non-whitespace containing `://`, an
/// `@`, or a path separator is a URL, an address, or a path. Its component parts are not words that
/// were spelled wrongly, they are not words at all, and no suggestion offered for them could ever
/// be applied.
///
/// **Identifiers are broken apart.** `getUserId` is three words, `HTTPServer` is two, and
/// `parse_aff_file` is three. Without this, checking code means either drowning in false positives
/// or skipping identifiers entirely — and identifiers are where the typos that survive review live,
/// because a misspelled name is copied, not corrected.
///
/// **Text between backticks is code, not prose.** A developer who writes `` `serde_json` `` in a
/// comment has already said that it is a name rather than a word, and a checker that argues with
/// them is a checker that gets configured away. The same rule covers fenced blocks, since a fence
/// is only a longer run of the same character.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::Tokenizer;
///
/// let tokenizer = Tokenizer::new();
/// let words = tokenizer.tokenize("parse_file with `serde_json`", 20);
///
/// let text: Vec<_> = words.iter().map(|word| word.text()).collect();
/// assert_eq!(text, ["parse", "file", "with"]);
/// assert_eq!(words[0].span().start, 20);
///
/// let unsplit = tokenizer.with_split_identifiers(false).tokenize("parseFile", 0);
/// assert_eq!(unsplit[0].text(), "parseFile");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tokenizer {
    split_identifiers: bool,
    skip_code_spans: bool,
}

impl Tokenizer {
    /// Creates a tokenizer that breaks identifiers into their component words.
    ///
    /// See [`Tokenizer`] for a tokenization example.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            split_identifiers: true,
            skip_code_spans: true,
        }
    }

    /// Sets whether identifiers are broken apart at case and underscore boundaries.
    ///
    /// Turning this off is for checking prose that happens to contain deliberate mixed case —
    /// brand names such as `iPhone` or `LaTeX` — where splitting produces two fragments neither of
    /// which is a word.
    ///
    /// See [`Tokenizer`] for an identifier-splitting example.
    #[must_use]
    pub const fn with_split_identifiers(mut self, split: bool) -> Self {
        self.split_identifiers = split;
        self
    }

    /// Sets whether text between matching runs of backticks is skipped.
    ///
    /// Turning this off is for text where a backtick is an ordinary character rather than markup,
    /// such as a shell script that quotes with them.
    ///
    /// See [`Tokenizer`] for the default code-span behavior.
    #[must_use]
    pub const fn with_skip_code_spans(mut self, skip: bool) -> Self {
        self.skip_code_spans = skip;
        self
    }

    /// Tokenizes `text`, returning words whose spans are relative to `base`.
    ///
    /// `base` is the offset of `text` within the file it came from, so that a word found inside an
    /// extracted comment still points at the right byte of the original source.
    ///
    /// See [`Tokenizer`] for token and span examples.
    #[must_use]
    pub fn tokenize(self, text: &str, base: usize) -> Vec<Word<'_>> {
        let mut words = Vec::new();
        self.tokenize_into(text, base, &mut words);
        words
    }

    /// Tokenizes into a reusable buffer.
    ///
    /// The method appends words from `text` to `words`, allowing callers checking many spans to
    /// reuse one allocation. See [`Tokenizer::tokenize`] for the returned-buffer form and
    /// [`Tokenizer`] for tokenization semantics.
    pub fn tokenize_into<'a>(self, text: &'a str, base: usize, words: &mut Vec<Word<'a>>) {
        if self.skip_code_spans && text.contains('`') {
            for_each_prose_region(text, &mut |offset, region| {
                self.with_skip_code_spans(false)
                    .tokenize_into(region, base.saturating_add(offset), words);
            });

            return;
        }

        // ASCII fast path: avoid per-character Unicode decoding when the entire span is ASCII.
        if text.is_ascii() {
            self.tokenize_ascii(text, base, words);
            return;
        }

        self.tokenize_unicode(text, base, words);
    }

    /// The full Unicode tokenization path, used when text contains non-ASCII bytes.
    fn tokenize_unicode<'a>(self, text: &'a str, base: usize, words: &mut Vec<Word<'a>>) {
        for (offset, chunk) in non_whitespace_chunks(text) {
            if is_not_prose(chunk) {
                continue;
            }

            for (inner, segment) in chunk.split_word_bound_indices() {
                let (start, trimmed) = trim_apostrophes(segment);

                if !starts_a_word(trimmed) {
                    continue;
                }

                // Unicode's word boundaries join letters across a full stop, so `build.rs` and
                // `checker.check` arrive here whole. They are dotted names, not words, and no
                // suggestion offered for them could be applied.
                if trimmed.contains('.') {
                    continue;
                }

                let at = base.saturating_add(offset).saturating_add(inner).saturating_add(start);

                if self.split_identifiers {
                    split_identifier(trimmed, at, words);
                } else {
                    words.push(Word::new(trimmed, Span::new(at, at.saturating_add(trimmed.len()))));
                }
            }
        }
    }

    /// ASCII fast path: whitespace splitting, non-prose filtering, and word boundary detection
    /// operate on bytes directly, avoiding Unicode decoding overhead.
    fn tokenize_ascii<'a>(self, text: &'a str, base: usize, words: &mut Vec<Word<'a>>) {
        let bytes = text.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            // Skip ASCII whitespace
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }

            let chunk_start = i;

            // Find end of non-whitespace chunk
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }

            let chunk = text.get(chunk_start..i).expect("ASCII byte offsets are character boundaries");

            if is_not_prose(chunk) {
                continue;
            }

            // Use the same Unicode word boundary segmentation for correctness, but with the
            // whitespace splitting already done cheaply via bytes.
            for (inner, segment) in chunk.split_word_bound_indices() {
                let (start, trimmed) = trim_apostrophes(segment);

                if !starts_a_word(trimmed) {
                    continue;
                }

                if trimmed.contains('.') {
                    continue;
                }

                let at = base.saturating_add(chunk_start).saturating_add(inner).saturating_add(start);

                if self.split_identifiers {
                    split_identifier(trimmed, at, words);
                } else {
                    words.push(Word::new(trimmed, Span::new(at, at.saturating_add(trimmed.len()))));
                }
            }
        }
    }
}

impl Default for Tokenizer {
    fn default() -> Self {
        Self::new()
    }
}

/// Yields each run of non-whitespace text, with its byte offset.
///
/// This is `split_whitespace` with the offsets kept. The offsets are what every span downstream is
/// built on, and recovering them afterwards by searching for the chunk would find the wrong
/// occurrence of any chunk that appears twice in a line.
fn non_whitespace_chunks(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut start: Option<usize> = None;

    text.char_indices()
        .map(Some)
        .chain(iter::once(None))
        .filter_map(move |entry| match entry {
            Some((index, c)) if c.is_whitespace() => {
                let from = start.take()?;
                text.get(from..index).map(|chunk| (from, chunk))
            }
            Some((index, _)) => {
                let _ = start.get_or_insert(index);
                None
            }
            None => {
                let from = start.take()?;
                text.get(from..).map(|chunk| (from, chunk))
            }
        })
}

/// Visits the stretches of `text` that are outside backticks, with their byte offsets.
///
/// A run of *n* backticks is closed by the next run of exactly *n*, which is `CommonMark`'s rule for
/// inline code and, because a fence is a run of three, covers fenced blocks as well. A run with no
/// closing partner is an ordinary character rather than markup, so the text after it is prose.
fn for_each_prose_region<'a>(text: &'a str, visit: &mut impl FnMut(usize, &'a str)) {
    let mut cursor = 0usize;
    let mut at = 0usize;

    while let Some(found) = text.get(at..).and_then(|rest| memchr(b'`', rest.as_bytes())) {
        let open = at.saturating_add(found);
        let ticks = run_length(text, open);

        let Some(close) = closing_run(text, open.saturating_add(ticks), ticks) else {
            // An unmatched run is not markup, so skip past it and keep looking.
            at = open.saturating_add(ticks);
            continue;
        };

        visit(cursor, text.get(cursor..open).expect("code span bounds come from this text"));

        cursor = close.saturating_add(ticks);
        at = cursor;
    }

    visit(cursor, text.get(cursor..).expect("code span cursor comes from this text"));
}

/// The number of backticks starting at `at`.
#[expect(clippy::string_slice, reason = "the offset comes from a backtick found in this text")]
fn run_length(text: &str, at: usize) -> usize {
    let rest = &text[at..];
    let mut length = 0;

    for byte in rest.bytes() {
        if byte != b'`' {
            break;
        }
        length += 1;
    }

    length
}

/// Finds the start of the next run of exactly `ticks` backticks, at or after `from`.
fn closing_run(text: &str, from: usize, ticks: usize) -> Option<usize> {
    let mut at = from;

    while let Some(found) = text.get(at..).and_then(|rest| memchr(b'`', rest.as_bytes())) {
        let start = at.saturating_add(found);
        let length = run_length(text, start);

        if length == ticks {
            return Some(start);
        }

        at = start.saturating_add(length);
    }

    None
}

/// Whether a chunk should be dropped whole rather than tokenized.
fn is_not_prose(chunk: &str) -> bool {
    if chunk.contains("://") || chunk.contains('@') || chunk.contains('/') || chunk.contains('\\') {
        return true;
    }

    if chunk.starts_with("www.") {
        return true;
    }

    // A hexadecimal literal is made of letters that are not words. `0xdeadbeef` would otherwise
    // tokenize into `xdeadbeef`, which no dictionary knows and no suggestion can fix.
    if chunk.starts_with("0x") || chunk.starts_with("0X") {
        return true;
    }

    !chunk.chars().any(char::is_alphabetic)
}

/// Whether a segment begins a word, as opposed to being punctuation or a number.
fn starts_a_word(segment: &str) -> bool {
    segment.chars().next().is_some_and(char::is_alphabetic)
}

/// Strips leading and trailing apostrophes, returning the offset of what is left and the text.
///
/// A quoted word arrives as `'word'` and a possessive as `word's`. The first apostrophe pair is
/// punctuation and the second is part of the word, and the difference is entirely positional.
fn trim_apostrophes(segment: &str) -> (usize, &str) {
    let is_apostrophe = |c: char| c == '\'' || c == '\u{2019}';

    let front = segment.trim_start_matches(is_apostrophe);
    let offset = segment.len().saturating_sub(front.len());

    (offset, front.trim_end_matches(is_apostrophe))
}

/// Splits an identifier into its component words.
///
/// Underscores are handled here rather than left to the segmenter because Unicode's word
/// boundaries deliberately treat `_` as a joiner: `parse_aff_file` is one Unicode word, which is
/// right for a programming language identifier and wrong for a dictionary lookup.
fn split_identifier<'a>(text: &'a str, base: usize, words: &mut Vec<Word<'a>>) {
    let mut start = 0usize;

    for (index, c) in text.char_indices() {
        if c == '_' {
            split_case_boundaries(text, start, index, base, words);
            start = index.saturating_add(c.len_utf8());
        }
    }

    split_case_boundaries(text, start, text.len(), base, words);
}

/// Splits `text[start..end]` at case boundaries, pushing each component word.
fn split_case_boundaries<'a>(text: &'a str, start: usize, end: usize, base: usize, words: &mut Vec<Word<'a>>) {
    let part = text.get(start..end).unwrap_or_default();

    let base = base.saturating_add(start);
    let mut word_start = 0usize;
    let mut previous: Option<char> = None;
    let mut chars = part.char_indices().peekable();

    while let Some((index, current)) = chars.next() {
        let following = chars.peek().map(|&(_, c)| c);

        if let Some(previous) = previous
            && index > word_start
            && is_case_boundary(previous, current, following)
        {
            push_word(part, word_start, index, base, words);
            word_start = index;
        }

        previous = Some(current);
    }

    push_word(part, word_start, part.len(), base, words);
}

/// Whether a word boundary falls immediately before `current`.
///
/// Two rules, which between them cover every casing convention in use:
///
/// * a lowercase-to-uppercase transition ends a word — `getUser` is `get` then `User`;
/// * within a run of capitals, the last one belongs to the following word — `HTTPServer` is `HTTP`
///   then `Server`, not `HTTPS` then `erver`.
const fn is_case_boundary(previous: char, current: char, following: Option<char>) -> bool {
    if !current.is_uppercase() {
        return false;
    }

    !previous.is_uppercase() || matches!(following, Some(character) if character.is_lowercase())
}

/// Pushes `text[start..end]` as a word, skipping anything that is not one.
fn push_word<'a>(text: &'a str, start: usize, end: usize, base: usize, words: &mut Vec<Word<'a>>) {
    let slice = text.get(start..end).unwrap_or_default();

    if !starts_a_word(slice) {
        return;
    }

    let at = base.saturating_add(start);
    words.push(Word::new(slice, Span::new(at, at.saturating_add(slice.len()))));
}

#[cfg(test)]
mod tests {
    use super::{is_case_boundary, push_word, run_length, split_case_boundaries};

    #[test]
    fn a_range_that_splits_a_character_yields_no_word_rather_than_a_panic() {
        // Both helpers slice by byte offset, so their guard is what stands between a caller that
        // hands them a bad range and a panic in the middle of checking a file.
        let mut words = Vec::new();

        split_case_boundaries("h\u{e9}llo", 0, 2, 0, &mut words);
        push_word("h\u{e9}llo", 0, 2, 0, &mut words);

        assert!(words.is_empty());

        split_case_boundaries("helloWorld", 0, "helloWorld".len(), 0, &mut words);
        push_word("word", 0, "word".len(), 0, &mut words);

        assert!(!words.is_empty());
        assert!(is_case_boundary('A', 'B', Some('c')));
        assert_eq!(run_length("``text", 0), 2);
    }
}
