use crate::{CheckOptions, CheckerBuilder, Diagnostic, Dictionary, Document, Error, Language, SegmentKind, SpellingReason, WordChecker};
use crate::{Misspelling, Word};
use cargo_spellotron_extract::{Segment, Suppressions, extract_into};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// A reusable document-level spell checker.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::{Checker, Dictionary, Language, SegmentKind};
///
/// # fn main() -> Result<(), cargo_spellotron_engine::Error> {
/// let dictionary = Dictionary::new("SET UTF-8\n", "3\nhello\nworld\nreads\n")?;
/// let checker = Checker::builder(dictionary)
///     .segments([SegmentKind::DocComment])
///     .build();
///
/// let source = "/// hello wrold\nfn reads() {}";
/// let diagnostics = checker.check_source(Language::Rust, source);
///
/// assert_eq!(diagnostics.len(), 1);
/// assert_eq!(diagnostics[0].word(), "wrold");
/// assert!(checker.word_checker().accepts("hello"));
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Checker {
    word_checking: Arc<WordChecker>,
    segments: Arc<[SegmentKind]>,
    replacements: Arc<BTreeMap<String, String>>,
    honor_suppressions: bool,
}

/// Reusable owned buffers for document checking.
///
/// Tokens borrow the source document and therefore cannot safely survive between calls. Every
/// other sizable buffer is owned and can be retained by a worker across documents.
///
/// See [`WordChecker::check_document_into`](crate::WordChecker::check_document_into) for usage.
#[derive(Debug, Default)]
pub struct CheckScratch {
    segments: Vec<Segment>,
    misspellings: Vec<Misspelling>,
    suggestions: Vec<String>,
    flagged: Vec<Misspelling>,
}

impl Checker {
    /// Starts building a checker over a parsed dictionary.
    ///
    /// See [`Checker`] for a complete builder example.
    #[must_use]
    pub fn builder(dictionary: Dictionary) -> CheckerBuilder {
        CheckerBuilder::new(dictionary)
    }

    /// Builds a checker directly from Hunspell `.aff` and `.dic` text.
    ///
    /// # Errors
    ///
    /// Returns an error when either dictionary document is invalid.
    ///
    /// See [`Checker`] for a builder example and [`Dictionary::new`] for dictionary construction.
    pub fn from_dictionary(aff: &str, dic: &str) -> Result<Self, Error> {
        Ok(Self::builder(Dictionary::new(aff, dic)?).build())
    }

    pub(crate) const fn from_parts(
        word_checker: Arc<WordChecker>,
        segments: Arc<[SegmentKind]>,
        replacements: Arc<BTreeMap<String, String>>,
        honor_suppressions: bool,
    ) -> Self {
        Self {
            word_checking: word_checker,
            segments,
            replacements,
            honor_suppressions,
        }
    }

    /// Checks one document.
    ///
    /// See [`Checker`] for a checking example.
    #[must_use]
    pub fn check(&self, document: Document<'_>) -> Vec<Diagnostic> {
        let options = CheckOptions::new(&self.segments)
            .with_replacements(&self.replacements)
            .honor_suppressions(self.honor_suppressions);

        self.word_checking.check_document(document, options)
    }

    /// Checks source text whose language is already known.
    ///
    /// See [`Checker`] for a checking example.
    #[must_use]
    pub fn check_source(&self, language: Language, source: &str) -> Vec<Diagnostic> {
        self.check(Document::new(language, source))
    }

    /// The lower-level word checker used by this document checker.
    ///
    /// See [`Checker`] for a checking example.
    #[must_use]
    pub fn word_checker(&self) -> &WordChecker {
        &self.word_checking
    }
}

/// Checks a document with a caller-owned word checker and borrowed options.
///
/// Most callers should use [`Checker`] or [`WordChecker::check_document`].
///
/// See [`Checker`] for a complete checking example.
#[must_use]
pub fn check_with_word_checker(word_checker: &WordChecker, document: Document<'_>, options: CheckOptions<'_>) -> Vec<Diagnostic> {
    word_checker.check_document(document, options)
}

pub fn check_document_impl(word_checker: &WordChecker, document: Document<'_>, options: CheckOptions<'_>) -> Vec<Diagnostic> {
    let mut scratch = CheckScratch::default();
    let mut diagnostics = Vec::new();

    check_document_into_impl(word_checker, document, options, &mut scratch, &mut diagnostics, |_, _| {});

    diagnostics
}

/// Checks a document into caller-owned output while reusing caller-owned scratch.
///
/// Most callers should use [`Checker`] or [`WordChecker::check_document_into`].
///
/// See [`WordChecker::check_into`] for buffer-reuse semantics and [`Checker`] for a higher-level
/// example.
pub fn check_with_word_checker_into(
    word_checker: &WordChecker,
    document: Document<'_>,
    options: CheckOptions<'_>,
    scratch: &mut CheckScratch,
    diagnostics: &mut Vec<Diagnostic>,
    observe: impl FnMut(SegmentKind, &Word<'_>),
) {
    word_checker.check_document_into(document, options, scratch, diagnostics, observe);
}

pub fn check_document_into_impl(
    word_checker: &WordChecker,
    document: Document<'_>,
    options: CheckOptions<'_>,
    scratch: &mut CheckScratch,
    diagnostics: &mut Vec<Diagnostic>,
    observe: impl FnMut(SegmentKind, &Word<'_>),
) {
    let source = document.source();

    // Move segments out so the rest of scratch can be borrowed mutably during iteration.
    let mut segments = core::mem::take(&mut scratch.segments);
    segments.clear();
    extract_into(document.language(), source, &mut segments);

    check_document_segments_into_impl(word_checker, source, &segments, options, scratch, diagnostics, observe);

    scratch.segments = segments;
}

/// Checks pre-extracted segments of `source` into caller-owned output, reusing caller-owned scratch.
///
/// Most callers should use [`Checker`] or [`WordChecker::check_document_segments_into`].
///
/// See [`WordChecker::check_into`] for buffer-reuse semantics and [`Checker`] for a higher-level
/// example.
pub fn check_with_word_checker_segments_into(
    word_checker: &WordChecker,
    source: &str,
    segments: &[Segment],
    options: CheckOptions<'_>,
    scratch: &mut CheckScratch,
    diagnostics: &mut Vec<Diagnostic>,
    observe: impl FnMut(SegmentKind, &Word<'_>),
) {
    word_checker.check_document_segments_into(source, segments, options, scratch, diagnostics, observe);
}

pub fn check_document_segments_into_impl(
    word_checker: &WordChecker,
    source: &str,
    segments: &[Segment],
    options: CheckOptions<'_>,
    scratch: &mut CheckScratch,
    diagnostics: &mut Vec<Diagnostic>,
    mut observe: impl FnMut(SegmentKind, &Word<'_>),
) {
    let mut words: Vec<Word<'_>> = Vec::new();
    let suppressions = options.suppressions().then(|| Suppressions::scan(source));

    diagnostics.clear();

    for &segment in segments.iter().filter(|segment| options.checks(segment.kind())) {
        let text = segment_text(segment, source);

        word_checker.check_into(
            text,
            segment.span().start,
            &mut scratch.misspellings,
            &mut words,
            &mut scratch.suggestions,
        );

        scratch.flagged.clear();
        flagged_into(options.replacements(), &words, &mut scratch.flagged);
        forbidden_into(options.forbidden(), &words, &mut scratch.flagged);

        for word in words.iter().filter(|word| word_checker.policy().admits_shape(word)).filter(|word| {
            suppressions
                .as_ref()
                .is_none_or(|directives| !directives.suppresses(word.span().start, word.text()))
        }) {
            observe(segment.kind(), word);
        }

        let segment_start = segment.span().start;
        let sic = options.sic();

        diagnostics.extend(
            scratch
                .misspellings
                .drain(..)
                .chain(scratch.flagged.drain(..))
                .map(|misspelling| (segment.kind(), misspelling))
                .filter(|finding| {
                    suppressions
                        .as_ref()
                        .is_none_or(|directives| !directives.suppresses(finding.1.span().start, finding.1.word()))
                })
                .filter(|finding| !(sic && sic_suppresses(text, segment_start, &finding.1)))
                .map(|(kind, finding)| Diagnostic::new(kind, finding)),
        );
    }

    arbitrate(diagnostics);
}

fn segment_text(segment: Segment, source: &str) -> &str {
    segment.text(source).unwrap_or_default()
}

fn flagged_into(configured: Option<&BTreeMap<String, String>>, words: &[Word<'_>], out: &mut Vec<Misspelling>) {
    if let Some(configured) = configured {
        out.extend(words.iter().filter_map(|word| {
            let replacement = replacement_for(configured, word.text())?;
            Some(Misspelling::flagged(word.text(), word.span(), replacement))
        }));
    }
}

fn forbidden_into(configured: Option<&BTreeSet<String>>, words: &[Word<'_>], out: &mut Vec<Misspelling>) {
    if let Some(configured) = configured {
        out.extend(
            words
                .iter()
                .filter(|word| is_forbidden(configured, word.text()))
                .map(|word| Misspelling::forbidden(word.text(), word.span())),
        );
    }
}

fn replacement_for<'a>(configured: &'a BTreeMap<String, String>, word: &str) -> Option<&'a str> {
    configured
        .get(word)
        .or_else(|| configured.get(&word.to_lowercase()))
        .map(String::as_str)
}

/// Whether `word` is forbidden, with the casing rule replacements use.
///
/// An entry that is all lowercase matches the word in any casing; an entry that carries a capital
/// must be matched exactly, so a project can forbid `Foo` without forbidding `foo`.
fn is_forbidden(configured: &BTreeSet<String>, word: &str) -> bool {
    configured.contains(word) || configured.contains(&word.to_lowercase())
}

/// Whether an editorial `[sic]` excuses this finding: either the marker follows the word, or the
/// finding is the `sic` inside the marker itself.
///
/// Only a genuine spelling verdict can be waved away this way: a configured replacement or a
/// forbidden term is project policy the author cannot annotate around. The marker may sit past
/// ordinary quote and punctuation characters, but a following lexical word ends the search so that
/// `[sic]` never reaches back over a neighbor to the word before it. The marker's own `sic` token
/// is suppressed too, so recognizing the convention does not introduce a finding of its own.
fn sic_suppresses(text: &str, segment_start: usize, finding: &Misspelling) -> bool {
    if !matches!(
        finding.reason(),
        SpellingReason::Unknown | SpellingReason::Capitalization | SpellingReason::Correction
    ) {
        return false;
    }

    let span = finding.span();
    let (Some(start), Some(end)) = (span.start.checked_sub(segment_start), span.end.checked_sub(segment_start)) else {
        return false;
    };

    if text.get(end..).is_some_and(sic_follows) {
        return true;
    }

    is_sic_marker_word(text, start, end, finding.word())
}

/// Whether `word` is the `sic` of a `[sic]` marker, bracketed immediately on both sides.
fn is_sic_marker_word(text: &str, start: usize, end: usize, word: &str) -> bool {
    word.eq_ignore_ascii_case("sic")
        && text.get(..start).and_then(|before| before.chars().next_back()) == Some('[')
        && text.get(end..).and_then(|after| after.chars().next()) == Some(']')
}

/// Whether `rest`, the text immediately after a word, is `[sic]` past only intervening punctuation.
fn sic_follows(rest: &str) -> bool {
    let mut chars = rest.chars();

    loop {
        match chars.next() {
            Some('[') => break,
            Some(character) if character.is_whitespace() || (!character.is_alphanumeric() && character != '_') => {}
            // A lexical word, or the end of the text, before any bracket: nothing to attach to.
            _ => return false,
        }
    }

    matches!(chars.next(), Some('s' | 'S'))
        && matches!(chars.next(), Some('i' | 'I'))
        && matches!(chars.next(), Some('c' | 'C'))
        && chars.next() == Some(']')
}

fn arbitrate(diagnostics: &mut Vec<Diagnostic>) {
    diagnostics.sort_by_key(|diagnostic| {
        let span = diagnostic.span();
        (span.start, span.end, spelling_precedence(diagnostic.reason()))
    });
    diagnostics.dedup_by(|right, left| right.span() == left.span());
}

const fn spelling_precedence(reason: SpellingReason) -> u8 {
    match reason {
        SpellingReason::Replacement => 0,
        SpellingReason::Forbidden => 1,
        SpellingReason::Correction => 2,
        SpellingReason::Capitalization => 3,
        SpellingReason::Unknown => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Policy, Span, WordList};

    #[test]
    fn a_segment_from_another_source_has_no_text() {
        let segment = Segment::new(SegmentKind::Comment, Span::new(10, 20));

        assert_eq!(segment_text(segment, "short"), "");
    }

    #[test]
    fn a_miscapitalized_allow_listed_word_is_arbitrated_alongside_ordinary_findings() {
        let mut allowed = WordList::new();
        allowed.insert("GitHub").expect("word list entry");
        let policy = Policy::builder().allowed_words(allowed).build();
        let word_checker = WordChecker::new(Dictionary::new("SET UTF-8\n", "1\nhello\n").expect("dictionary"), policy);

        let source = "// github wrold";
        let found = check_with_word_checker(&word_checker, Document::new(Language::Rust, source), CheckOptions::default());

        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|diagnostic| {
            diagnostic.word() == "github"
                && diagnostic.reason() == SpellingReason::Capitalization
                && diagnostic.expected() == Some("GitHub")
        }));
        assert_eq!(
            [
                SpellingReason::Replacement,
                SpellingReason::Forbidden,
                SpellingReason::Correction,
                SpellingReason::Capitalization,
                SpellingReason::Unknown,
            ]
            .map(spelling_precedence),
            [0, 1, 2, 3, 4]
        );
    }
}
