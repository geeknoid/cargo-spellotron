use caseless::Caseless;
use core::ops::Range;

/// The marker a directive is written with.
const MARKER: &str = "spellotron:ignore";

/// Which findings a directive comment withdraws.
///
/// A word list is the right answer for a word that recurs; a directive is the right answer for a
/// word that appears once. Having only the former pushes one-off words into a shared list, where
/// nobody ever removes them and where they go on accepting a genuine typo years after the comment
/// that needed them was deleted.
///
/// # Writing one
///
/// A directive is the text `spellotron:ignore` anywhere in a line. It is found in the raw source
/// rather than in an extracted comment, which is what makes it work in every language the tool
/// supports — including the ones with no comment syntax at all — without a table needing to know
/// about it. The cost is that the text is recognized wherever it appears, a string literal
/// included, and that is the deliberate trade: a directive that only worked in the languages
/// someone remembered to update would be worse than useless, because its failure is silent.
///
/// | Written | Withdraws findings |
/// |---|---|
/// | `spellotron:ignore` | on the line it appears on |
/// | `spellotron:ignore-next-line` | on the following line |
/// | `spellotron:ignore-start` … `spellotron:ignore-end` | between the two, inclusive |
/// | `spellotron:ignore-file` | in the whole file |
///
/// Any of them may be followed by the words it applies to, so that a directive excusing one word
/// does not excuse a real typo sitting beside it:
///
/// ```text
/// // The Xyzzy protocol handles teh handshake.  spellotron:ignore Xyzzy
/// ```
///
/// reports `teh` and not `Xyzzy`. Naming words narrows what is withdrawn without changing how far
/// the directive reaches, so `spellotron:ignore-file Xyzzy` excuses that one word everywhere and
/// leaves the rest of the file checked. With no words after it, a directive withdraws every
/// finding in its scope, which is what all four forms mean on their own.
///
/// # Case
///
/// A word written entirely in lowercase covers the word in any casing, so `spellotron:ignore xyzzy`
/// covers `Xyzzy` and `XYZZY` as well. A word carrying a capital is covered exactly, so
/// `spellotron:ignore MacOS` says nothing about `macos`. This is the rule a word list uses, and a
/// directive that read its words differently would be a second rule to learn for no gain.
///
/// The line a directive is written on is always suppressed from the marker onward, whatever its
/// scope. Otherwise `spellotron:ignore-next-line Xyzzy` would report `Xyzzy` on the very line that
/// asked for it to be excused.
///
/// An unclosed `spellotron:ignore-start` runs to the end of the file, which is the reading that
/// cannot silently do nothing. Several directives may share a line, and each is read in turn — so
/// prose documenting a region, which names both of its ends in one sentence, does not accidentally
/// open one.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_extract::Suppressions;
///
/// let source = "// Xyzzy and teh. spellotron:ignore Xyzzy\n";
/// let suppressions = Suppressions::scan(source);
///
/// assert!(!suppressions.is_empty());
/// assert!(suppressions.suppresses(source.find("Xyzzy").expect("word"), "Xyzzy"));
/// assert!(!suppressions.suppresses(source.find("teh").expect("word"), "teh"));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Suppressions {
    regions: Vec<Region>,
}

/// A byte range of the source, and the words the directive that made it named.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Region {
    span: Range<usize>,

    /// Empty means every word.
    words: Vec<String>,
}

impl Suppressions {
    /// Finds every directive in `source`.
    ///
    /// See the [`Suppressions`] example for scanning and querying directives.
    #[must_use]
    pub fn scan(source: &str) -> Self {
        let mut regions = Vec::new();
        let mut open: Option<Region> = None;
        let mut at = 0usize;
        let mut lines = source.split_inclusive('\n').peekable();

        while let Some(line) = lines.next() {
            let line_end = at.saturating_add(line.len());
            let next_end = lines.peek().map_or(line_end, |next| line_end.saturating_add(next.len()));

            // Every marker on the line, not just the first: prose that documents the directives
            // writes `-start` and `-end` on one line, and reading only the first would open a
            // region that swallows the rest of the file.
            let found: Vec<(usize, usize, Scope)> = line
                .match_indices(MARKER)
                .filter_map(|(offset, _)| {
                    let (length, scope) = directive_at(line.get(offset..)?)?;
                    Some((offset, offset.saturating_add(length), scope))
                })
                .collect();

            for (which, &(offset, after, scope)) in found.iter().enumerate() {
                let marker_at = at.saturating_add(offset);

                // A directive's words stop at the next marker, so that one directive does not read
                // the next one's text as a word it was asked to excuse.
                let until = found.get(which.saturating_add(1)).map_or(line.len(), |&(next, _, _)| next);
                let words = words(line.get(after..until).unwrap_or_default());

                // Everything from the marker to the end of the line belongs to the directive, and
                // is never checked. It has to be unconditional: a directive that named a word
                // would otherwise report its own marker, and one that named none would still
                // report whatever a language wrote after it to close the comment.
                regions.push(Region {
                    span: marker_at..line_end,
                    words: Vec::new(),
                });

                match scope {
                    Scope::Line => regions.push(Region { span: at..line_end, words }),
                    Scope::NextLine => regions.push(Region {
                        span: line_end..next_end,
                        words,
                    }),
                    Scope::File => regions.push(Region {
                        span: 0..source.len(),
                        words,
                    }),
                    Scope::Start => {
                        // A second `-start` before the first is closed extends the region rather
                        // than nesting, since a region has nothing to nest.
                        if open.is_none() {
                            open = Some(Region {
                                span: at..source.len(),
                                words,
                            });
                        }
                    }
                    Scope::End => {
                        if let Some(mut region) = open.take() {
                            region.span.end = line_end;
                            regions.push(region);
                        }
                    }
                }
            }

            at = line_end;
        }

        // An unclosed region runs to the end of the file, which is the reading that cannot
        // silently do nothing.
        regions.extend(open);

        Self { regions }
    }

    /// Whether a finding for `word` at `offset` has been withdrawn.
    ///
    /// A region that names no words withdraws every finding within it; one that names words
    /// withdraws only those, matched as [`Suppressions`] describes.
    ///
    /// See the [`Suppressions`] example for word-specific suppression.
    #[must_use]
    pub fn suppresses(&self, offset: usize, word: &str) -> bool {
        self.regions
            .iter()
            .any(|region| region.span.contains(&offset) && (region.words.is_empty() || region.words.iter().any(|named| names(named, word))))
    }

    /// Whether the source held no directives at all, which is the usual case.
    ///
    /// See the [`Suppressions`] example for checking a scan result.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }
}

/// Whether the word `named` by a directive covers `word` as it was written.
///
/// The rule is the word list's: a name in lowercase covers every casing, and a name carrying a
/// capital carries it because the capital is the point. Most words are named as they appear in
/// prose, where the same word is capitalized at the start of a sentence and not in the middle of
/// one, and asking for both would be a directive longer than the line it excuses.
///
/// The word is only lowercased when there is something to gain by it, which keeps the usual
/// comparison — two lowercase words that simply differ — allocation free.
fn names(named: &str, word: &str) -> bool {
    if named == word {
        return true;
    }

    !named.chars().any(char::is_uppercase) && case_fold_key(named) == case_fold_key(word)
}

/// Produces the Unicode Default Case Folding key used by directive word matching.
fn case_fold_key(text: &str) -> String {
    text.chars().default_case_fold().collect()
}

/// How far a directive reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Line,
    NextLine,
    File,
    Start,
    End,
}

/// Reads a directive token at the start of `rest`.
fn directive_at(rest: &str) -> Option<(usize, Scope)> {
    for (token, scope) in [
        ("spellotron:ignore-next-line", Scope::NextLine),
        ("spellotron:ignore-start", Scope::Start),
        ("spellotron:ignore-file", Scope::File),
        ("spellotron:ignore-line", Scope::Line),
        ("spellotron:ignore-end", Scope::End),
        (MARKER, Scope::Line),
    ] {
        if let Some(tail) = rest.strip_prefix(token)
            && tail
                .chars()
                .next()
                .is_none_or(|character| !character.is_alphanumeric() && character != '_' && character != '-')
        {
            return Some((token.len(), scope));
        }
    }

    None
}

/// The words named after a directive.
///
/// A trailing comment terminator is not one of them: `/* spellotron:ignore Xyzzy */` names `Xyzzy`,
/// and a reader who had to write the directive last on the line to avoid naming `*/` would find
/// that out by the directive silently not working. Punctuation is stripped from each end of a word
/// and anything with no letter or digit left in it is dropped, which is what rules out `-->` —
/// whose dashes are legitimate *inside* a word and so cannot simply be trimmed away.
fn words(tail: &str) -> Vec<String> {
    tail.split(|c: char| c.is_whitespace() || c == ',')
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '\''))
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .map(String::from)
        .collect()
}
