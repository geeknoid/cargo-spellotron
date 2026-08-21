//! Text that is not checked because of its shape rather than its spelling.
//!
//! A word list answers "this word is fine". Some false positives are not words at all: a license
//! header, a base64 blob, a commit hash, an `@author` line, a ticket identifier. Listing each
//! occurrence never converges, because the next one differs. A pattern describes the shape once.

use crate::Error;
use core::ops::Range;
use regex::{Regex, RegexSet};

/// Compiled skip patterns, ready to be applied to a file.
///
/// The default ignores nothing, which is what a configuration with no patterns means and what a
/// cache nobody can reach degrades to.
#[derive(Debug, Default)]
pub struct Ignores {
    /// Tried first, because it answers "does any of these match at all" in one pass, and almost
    /// every file matches none of them.
    any: Option<RegexSet>,

    patterns: Vec<Regex>,
}

impl Ignores {
    /// Compiles `patterns`.
    ///
    /// # Errors
    ///
    /// Fails if a pattern is not a valid regular expression, naming the pattern and the setting it
    /// was written in. Diagnosing it here, before any file is read, is what stops a typo in a
    /// pattern from looking like a checker that quietly stopped working.
    pub(crate) fn compile(patterns: &[String]) -> Result<Self, Error> {
        if patterns.is_empty() {
            return Ok(Self::default());
        }

        let compiled = patterns
            .iter()
            .map(|pattern| {
                Regex::new(pattern).map_err(|error| Error::Setting {
                    key: String::from("options.skip-patterns"),
                    detail: format!("`{pattern}` is not a valid regular expression: {error}"),
                })
            })
            .collect::<Result<Vec<Regex>, Error>>()?;

        // The set is a prefilter and nothing more, so a set the compiler refuses — the combined
        // program has a size limit of its own, which a handful of large patterns can pass — costs
        // the shortcut and not the feature. The patterns are still run one by one.
        Ok(Self {
            any: RegexSet::new(patterns).ok(),
            patterns: compiled,
        })
    }

    /// Whether nothing is ignored, which is the usual case and worth not paying for.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Every stretch of `text` covered by a pattern, in the order the patterns were written.
    ///
    /// Overlapping matches are left overlapping rather than merged: the only question asked of the
    /// result is whether a span falls inside one of them, and merging would cost a sort to answer
    /// the same question.
    #[must_use]
    pub(crate) fn matches(&self, text: &str) -> Vec<Range<usize>> {
        if self.patterns.is_empty() {
            return Vec::new();
        }

        if self.any.as_ref().is_some_and(|any| !any.is_match(text)) {
            return Vec::new();
        }

        self.patterns
            .iter()
            .flat_map(|pattern| pattern.find_iter(text).map(|found| found.range()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::Ignores;
    use crate::Error;

    #[test]
    fn no_patterns_ignore_nothing() {
        let ignores = Ignores::compile(&[]).expect("nothing to compile");

        assert!(ignores.is_empty());
        assert!(ignores.matches("anything at all").is_empty());
    }

    #[test]
    fn a_pattern_covers_the_text_it_matches() {
        let ignores = Ignores::compile(&[String::from("SPDX-[A-Za-z-]+: [^\n]*")]).expect("a valid pattern");

        let covered = ignores.matches("// SPDX-License-Identifier: Apache-2.0\nlet wrold = 1;\n");

        assert_eq!(covered.len(), 1);
        assert_eq!(covered[0], 3..38);
    }

    #[test]
    fn every_pattern_contributes_its_matches() {
        let ignores = Ignores::compile(&[String::from("[0-9a-f]{7,}"), String::from("@author [^\n]*")]).expect("two valid patterns");

        let covered = ignores.matches("deadbeef and @author Someone");

        assert_eq!(covered.len(), 2, "{covered:?}");
    }

    #[test]
    fn a_file_matching_nothing_costs_no_second_pass() {
        // The fast path exists because almost every file matches none of the patterns, and it must
        // answer the same as the slow one.
        let ignores = Ignores::compile(&[String::from("xyzzy")]).expect("a valid pattern");

        assert!(ignores.matches("nothing of the sort here").is_empty());
    }

    #[test]
    fn a_pattern_that_is_not_a_regular_expression_names_itself_and_its_setting() {
        let error = Ignores::compile(&[String::from("(unclosed")]).expect_err("refused");

        assert!(matches!(error, Error::Setting { .. }));

        let message = error.to_string();
        assert!(message.contains("options.skip-patterns"), "{message}");
        assert!(message.contains("(unclosed"), "{message}");
    }

    #[test]
    fn a_pattern_the_set_will_not_hold_still_works_one_at_a_time() {
        // The set and the individual patterns have separate size limits, so a pattern can compile
        // alone and still be refused as part of a set. The set is only a shortcut, so losing it
        // must cost speed rather than correctness.
        let huge = format!("[0-9]{{1000}}{}", "(a|b|c|d|e|f|g|h)".repeat(400));

        let ignores = Ignores::compile(&[huge]).expect("a pattern the set refuses still compiles alone");

        assert!(!ignores.is_empty(), "the patterns are run one by one without the prefilter");
        assert!(ignores.matches("nothing like it here").is_empty());
    }
}
