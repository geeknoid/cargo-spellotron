//! Rewriting a file from the spans the checker reported.
//!
//! The checker hands back a byte span per misspelling, and a fixer is only as trustworthy as those
//! spans are: an off-by-one in an extractor is a cosmetic defect in `check` and a corrupted source
//! file in `fix`. So every edit is verified against the text it claims to replace before anything
//! is written, and a span that does not hold the word it was recorded for stops the file rather
//! than being applied and hoped about.

use crate::report::Finding;
use cargo_spellotron_engine::Span;
use core::error;
use core::fmt;

/// One replacement: the span to overwrite, and what to write there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Edit {
    /// Where in the source the replacement goes.
    pub span: Span,

    /// The word as it stands, which the span must still hold.
    pub from: String,

    /// The word to put there.
    pub to: String,
}

/// Why a file could not be rewritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Rejected {
    /// A span reached past the end of the source, or did not fall on a character boundary.
    OutOfBounds {
        /// The span that did not fit.
        span: Span,
    },

    /// The span held something other than the word the finding recorded.
    Moved {
        /// The span that was checked.
        span: Span,

        /// The word the finding recorded.
        expected: String,

        /// What is actually there.
        found: String,
    },

    /// Two edits covered the same bytes.
    Overlapping {
        /// The span that begins before the previous one ends.
        span: Span,
    },
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds { span } => {
                write!(f, "the span {}..{} is not inside the file", span.start, span.end)
            }
            Self::Moved { span, expected, found } => {
                write!(f, "the span {}..{} holds `{found}` rather than `{expected}`", span.start, span.end)
            }
            Self::Overlapping { span } => {
                write!(f, "the span {}..{} overlaps the previous edit", span.start, span.end)
            }
        }
    }
}

impl error::Error for Rejected {}

/// The one correction a finding can be applied without asking, if it has one.
///
/// Exactly one suggestion, or none. A word with three plausible corrections is a question for a
/// person: picking the first would be right often enough to be trusted and wrong often enough to
/// be dangerous, which is the worst combination a rewriting tool can have.
///
/// `certain_only` withdraws the findings whose single suggestion is a guess — a near-miss the
/// dictionary computed on the spot — leaving those whose correction somebody checked: a known
/// misspelling, a configured replacement, a word written in the wrong case. That is the
/// difference between a fix run in a hook and a fix run under supervision, and it is why the
/// distinction is drawn here rather than left to a reader of the diff.
#[must_use]
pub(crate) fn unambiguous(finding: &Finding, certain_only: bool) -> Option<Edit> {
    if certain_only && !finding.is_certain() {
        return None;
    }
    let mut suggestions = finding.suggestions();

    let only = suggestions.next()?;
    if suggestions.next().is_some() {
        return None;
    }

    Some(replacement(finding, only))
}

/// Constructs an edit for a selected replacement.
#[must_use]
pub(crate) fn replacement(finding: &Finding, to: &str) -> Edit {
    Edit {
        span: finding.span(),
        from: finding.word().to_owned(),
        to: to.to_owned(),
    }
}

/// Rewrites `source` with `edits` applied, or says why it will not.
///
/// `edits` need not be in order. Nothing is written unless every edit is verified, so a file is
/// either rewritten exactly as described or left alone: a half-applied set of corrections is a
/// file the user has to repair by hand.
///
/// # Errors
///
/// Fails if any span is not inside the source, no longer holds the word it was recorded for, or
/// overlaps another edit.
pub(crate) fn apply(source: &str, edits: &[Edit]) -> Result<String, Rejected> {
    let mut ordered: Vec<&Edit> = edits.iter().collect();
    ordered.sort_by_key(|edit| edit.span.start);

    let mut out = String::with_capacity(source.len());
    let mut taken = 0usize;

    for edit in ordered {
        let span = edit.span;

        if span.start < taken {
            return Err(Rejected::Overlapping { span });
        }

        let (Some(before), Some(covered)) = (source.get(taken..span.start), source.get(span.start..span.end)) else {
            return Err(Rejected::OutOfBounds { span });
        };

        if covered != edit.from {
            return Err(Rejected::Moved {
                span,
                expected: edit.from.clone(),
                found: covered.to_owned(),
            });
        }

        out.push_str(before);
        out.push_str(&edit.to);
        taken = span.end;
    }

    out.push_str(tail(source, taken)?);

    Ok(out)
}

/// What is left of `source` after the last edit.
///
/// Split out so that the refusal can be tested. An ordinary run cannot reach it, because `taken` is
/// the end of a span that has already been sliced successfully, but the answer to "what if it were
/// not" has to be a refusal rather than a shortened file: this string is about to be written over
/// what the user wrote.
fn tail(source: &str, taken: usize) -> Result<&str, Rejected> {
    source.get(taken..).ok_or_else(|| Rejected::OutOfBounds {
        span: Span::new(taken, source.len()),
    })
}

#[cfg(test)]
mod tests {
    use super::{Edit, Rejected, apply, tail, unambiguous};
    use crate::report::Finding;
    use cargo_spellotron_engine::SegmentKind;
    use cargo_spellotron_engine::{Misspelling, Span};

    fn edit(start: usize, end: usize, from: &str, to: &str) -> Edit {
        Edit {
            span: Span::new(start, end),
            from: from.to_owned(),
            to: to.to_owned(),
        }
    }

    fn finding(word: &str, suggestions: &[&str]) -> Finding {
        let suggestions: Vec<String> = suggestions.iter().map(|s| (*s).to_owned()).collect();

        Finding::spelling(
            SegmentKind::Comment,
            Misspelling::new(word, Span::new(3, 3 + word.len()), &suggestions),
        )
    }

    fn corrected(word: &str, correction: &str) -> Finding {
        Finding::spelling(
            SegmentKind::Comment,
            Misspelling::corrected(word, Span::new(3, 3 + word.len()), &[correction.to_owned()]),
        )
    }

    #[test]
    fn a_guess_is_not_applied_when_only_a_checked_answer_will_do() {
        // One suggestion, but the dictionary computed it a moment ago and nobody has agreed with
        // it. `--certain` exists to keep exactly this out of an unattended rewrite.
        assert_eq!(unambiguous(&finding("wrold", &["world"]), true), None);
    }

    #[test]
    fn a_checked_answer_is_applied_even_when_only_those_will_do() {
        let edit = unambiguous(&corrected("recieve", "receive"), true).expect("the corpus checked this");

        assert_eq!(edit.to, "receive");
    }

    #[test]
    fn one_edit_replaces_exactly_its_span() {
        let source = "// the wrold turns\n";

        let fixed = apply(source, &[edit(7, 12, "wrold", "world")]).expect("applies");

        assert_eq!(fixed, "// the world turns\n");
    }

    #[test]
    fn edits_are_applied_whatever_order_they_are_given_in() {
        // Findings arrive in the order the segments were scanned, which is not necessarily the
        // order of the file once several segments are in play.
        let source = "// teh wrold\n";

        let fixed = apply(source, &[edit(7, 12, "wrold", "world"), edit(3, 6, "teh", "the")]).expect("applies");

        assert_eq!(fixed, "// the world\n");
    }

    #[test]
    fn edits_whose_spans_touch_are_not_overlapping() {
        let fixed = apply("tehwrold", &[edit(0, 3, "teh", "the"), edit(3, 8, "wrold", "world")]).expect("applies");

        assert_eq!(fixed, "theworld");
    }

    #[test]
    fn a_replacement_of_a_different_length_moves_the_rest_of_the_file() {
        let source = "// a wrold and a wrold\n";

        let fixed = apply(source, &[edit(5, 10, "wrold", "worldwide"), edit(17, 22, "wrold", "wo")]).expect("applies");

        assert_eq!(fixed, "// a worldwide and a wo\n");
    }

    #[test]
    fn nothing_to_do_leaves_the_source_exactly_as_it_was() {
        let source = "// nothing wrong here\n";

        assert_eq!(apply(source, &[]).expect("applies"), source);
    }

    #[test]
    fn a_span_that_no_longer_holds_its_word_is_refused() {
        // The guarantee the whole command rests on: a stale span rewrites the wrong bytes, and a
        // spell checker that corrupts source files is worse than no spell checker.
        let source = "// the world turns\n";

        let error = apply(source, &[edit(7, 12, "wrold", "world")]).expect_err("the word moved");

        assert!(matches!(error, Rejected::Moved { .. }));
        assert!(error.to_string().contains("`world`"), "{error}");
    }

    #[test]
    fn a_span_past_the_end_of_the_file_is_refused() {
        let source = "// short\n";

        let error = apply(source, &[edit(20, 25, "wrold", "world")]).expect_err("past the end");

        assert!(matches!(error, Rejected::OutOfBounds { .. }));
    }

    #[test]
    fn a_span_that_splits_a_character_is_refused_rather_than_panicking() {
        // Slicing a `str` at a byte that is not a character boundary panics, so this is the case
        // that decides whether a bad span is an error message or a crash.
        let source = "// naïve\n";

        let error = apply(source, &[edit(6, 8, "ï", "i")]).expect_err("not a boundary");

        assert!(matches!(error, Rejected::OutOfBounds { .. }));
    }

    #[test]
    fn overlapping_edits_are_refused() {
        let source = "// the wrold turns\n";

        let error = apply(source, &[edit(7, 12, "wrold", "world"), edit(9, 14, "old t", "x")]).expect_err("they overlap");

        assert!(matches!(error, Rejected::Overlapping { .. }));
    }

    #[test]
    fn a_refused_edit_leaves_every_other_edit_unapplied() {
        // All or nothing: a file half corrected and half not is one the user has to repair by
        // hand, and they cannot tell by looking which half is which.
        let source = "// teh wrold\n";

        let error = apply(source, &[edit(3, 6, "teh", "the"), edit(7, 12, "world", "world")]).expect_err("the second edit is stale");

        assert!(matches!(error, Rejected::Moved { .. }));
    }

    #[test]
    fn every_refusal_says_which_bytes_it_is_about() {
        // The message is all a user gets when a correction is declined, and "something was wrong
        // with a span" is not enough to find the file, let alone the word.
        let source = "// the wrold turns\n";

        let past_the_end = apply(source, &[edit(20, 25, "wrold", "world")]).expect_err("past the end");
        assert_eq!(past_the_end.to_string(), "the span 20..25 is not inside the file");

        let overlapping = apply(source, &[edit(7, 12, "wrold", "world"), edit(9, 14, "old t", "x")]).expect_err("they overlap");
        assert_eq!(overlapping.to_string(), "the span 9..14 overlaps the previous edit");

        let moved = apply("// the world turns\n", &[edit(7, 12, "wrold", "world")]).expect_err("the word moved");
        assert_eq!(moved.to_string(), "the span 7..12 holds `world` rather than `wrold`");
    }

    #[test]
    fn a_single_suggestion_is_applied_without_asking() {
        let edit = unambiguous(&finding("wrold", &["world"]), false).expect("one suggestion");

        assert_eq!(edit.from, "wrold");
        assert_eq!(edit.to, "world");
    }

    #[test]
    fn several_suggestions_are_a_question_rather_than_a_correction() {
        assert_eq!(unambiguous(&finding("parsr", &["parse", "parser"]), false), None);
    }

    #[test]
    fn a_word_with_no_suggestion_is_left_alone() {
        assert_eq!(unambiguous(&finding("xyzzy", &[]), false), None);
    }

    #[test]
    fn a_remainder_that_cannot_be_taken_is_refused_rather_than_dropped() {
        // No edit set produces this: the offset is always the end of a span that was sliced a
        // moment earlier. It is written down because the alternative to refusing is handing back a
        // string shorter than the file it is about to replace.
        let rejected = tail("h\u{e9}llo", 2).expect_err("an offset inside a character is not a boundary");

        assert!(
            matches!(rejected, Rejected::OutOfBounds { span } if span.start == 2 && span.end == 6),
            "{rejected:?}"
        );

        assert_eq!(tail("hello", 5).expect("the end of a string is a boundary"), "");
    }
}
