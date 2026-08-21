use crate::WordError;
use crate::casefold::case_fold_key;
use alloc::borrow::Cow;
use compact_str::CompactString;
use rustc_hash::FxHashMap;
use std::sync::OnceLock;

/// Words that are always wrong, and what each one was meant to be.
///
/// A dictionary answers a weak question — *have I seen this word?* — and a word it has not seen may
/// be a typo, a surname, or a word coined last Tuesday. A corpus answers a much stronger one: *this
/// exact sequence of letters is a misspelling of that word, and somebody has already checked*. The
/// strength is what makes it worth having alongside a dictionary rather than instead of one: a
/// correction backed by the corpus is a fact rather than a guess, so it can be written into a file
/// without asking, while a dictionary's near-misses cannot.
///
/// It is consulted only for words the dictionary has already rejected, so it can add no false
/// positive that was not there already. What it adds is the right answer to a finding that would
/// otherwise carry a list of guesses.
///
/// # Case
///
/// Entries are keyed with Unicode Default Case Folding and matched without regard to case, because
/// a typo is the same typo at the start of a sentence. The corrections that come back are recased
/// to match how the word was actually written, so `Recieved` is corrected to `Received` and
/// `RECIEVED` to `RECEIVED`, and a fix never quietly changes the capitalization of the line it
/// repairs.
///
/// # Cost
///
/// A corpus worth having holds a hundred thousand entries, and a hundred thousand entries cost
/// forty milliseconds to index however carefully it is done. That is most of the time a small clean
/// run takes, and it would be spent on every save of a file with nothing wrong in it — so it is not
/// spent until a word actually misses. Text handed to [`Corpus::extend_from_text`] is checked line
/// by line and then kept as it was; the table is built the first time somebody asks about a word,
/// which for a project with nothing misspelled in it is never.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::Corpus;
///
/// let mut corpus = Corpus::new();
/// corpus.extend_from_text("recieve,receive\n")?;
///
/// assert_eq!(corpus.corrections("Recieve"), Some(vec!["Receive".to_string()]));
/// assert_eq!(corpus.len(), 1);
/// assert!(!corpus.is_empty());
/// # Ok::<(), cargo_spellotron_engine::WordError>(())
/// ```
#[derive(Debug, Clone, Default)]
pub struct Corpus {
    /// The text of every corpus loaded, in the order it was loaded.
    sources: Vec<Cow<'static, str>>,

    /// The index over `sources`, built on the first question and not before.
    entries: OnceLock<FxHashMap<CompactString, CompactString>>,
}

impl Corpus {
    /// Creates an empty corpus.
    ///
    /// See [`Corpus`] for a complete loading and lookup example.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds every entry in `text`.
    ///
    /// One entry per line, as `typo,correction[,correction...]`, ignoring blank lines and `#`
    /// comments. The format is the upstream corpora's own, so that refreshing a vendored copy is a
    /// download rather than a conversion, and so that a project writing its own can lift entries
    /// from either.
    ///
    /// A later corpus wins where it names a word an earlier one did, which is how a project
    /// disagrees with a correction that ships inside the binary.
    ///
    /// # Errors
    ///
    /// Fails if a line is not an entry: a typo with no correction, or a typo containing whitespace
    /// that no token could ever match. Every line is checked here, so the table built later cannot
    /// fail.
    ///
    /// See [`Corpus`] for a complete loading example.
    pub fn extend_from_text(&mut self, text: impl Into<Cow<'static, str>>) -> Result<(), WordError> {
        let text = text.into();

        for line in text.lines() {
            // Fast path: most lines are plainly entries; full parsing is for the rare exceptions.
            if !plainly_an_entry(line) {
                let _unused = entry_in(line)?;
            }
        }

        self.sources.push(text);

        // Invalidate stale index on reload.
        self.entries = OnceLock::new();

        Ok(())
    }

    /// What `word` was meant to be, recased to match how it was written, best first.
    ///
    /// `None` when the corpus does not know the word, which is the answer for all but a handful of
    /// the words any run will ask about.
    ///
    /// See [`Corpus`] for a case-preserving correction example.
    #[must_use]
    pub fn corrections(&self, word: &str) -> Option<Vec<String>> {
        let entries = self.entries.get_or_init(|| index(&self.sources));

        let corrections = match entries.get(word) {
            Some(corrections) => corrections,
            None => entries.get(case_fold_key(word).as_str())?,
        };

        Some(corrections.split(SEPARATOR).map(|correction| recase(word, correction)).collect())
    }

    /// How many typos the corpus knows.
    ///
    /// Asking builds the table, so this is a question for a report rather than for a hot path.
    ///
    /// See [`Corpus`] for a complete lifecycle example.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.get_or_init(|| index(&self.sources)).len()
    }

    /// Whether the corpus knows nothing.
    ///
    /// See [`Corpus`] for a complete lifecycle example.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        // Not `len() == 0`, so that the ordinary case of a checker built with no corpus at all
        // answers without building anything.
        self.sources.is_empty() || self.len() == 0
    }

    /// Iterates over the indexed entries as `(typo, corrections_csv)` pairs.
    ///
    /// Calling this builds the index if it has not been built yet.
    ///
    /// # Examples
    ///
    /// ```
    /// use cargo_spellotron_engine::Corpus;
    ///
    /// let mut corpus = Corpus::new();
    /// corpus.extend_from_text("recieve,receive\nteh,the\n").unwrap();
    ///
    /// let entries: Vec<(&str, &str)> = corpus.iter().collect();
    /// assert_eq!(entries.len(), 2);
    /// ```
    pub fn iter(&self) -> CorpusIter<'_> {
        CorpusIter(self.entries.get_or_init(|| index(&self.sources)).iter())
    }
}

/// An iterator over the entries of a [`Corpus`].
///
/// Created by [`Corpus::iter`]. Each item is `(typo, corrections)` where corrections is the raw
/// comma-separated list as stored.
#[derive(Debug)]
pub struct CorpusIter<'a>(std::collections::hash_map::Iter<'a, CompactString, CompactString>);

impl<'a> Iterator for CorpusIter<'a> {
    type Item = (&'a str, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for CorpusIter<'_> {}

impl<'a> IntoIterator for &'a Corpus {
    type Item = (&'a str, &'a str);
    type IntoIter = CorpusIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// What separates one correction from the next, both in a file and in a stored entry.
const SEPARATOR: char = ',';

/// A rough lower bound on the bytes one entry occupies, used to size the table before filling it.
///
/// The bundled corpus averages a little over twenty; twelve leaves room for a corpus of nothing but
/// short words without over-reserving enough to matter for a small one.
const BYTES_PER_ENTRY: usize = 12;

/// Whether `line` is beyond argument an entry, decided without reading all of it.
///
/// A line that begins with a letter, holds a comma, and has neither whitespace before that comma
/// nor an empty field after it is an entry, and no further reading can change that. Everything
/// else — including every line this says nothing about — is read in full by [`entry_in`].
fn plainly_an_entry(line: &str) -> bool {
    let Some((typo, corrections)) = line.split_once(SEPARATOR) else {
        return false;
    };

    typo.starts_with(|character: char| character.is_ascii_lowercase())
        && !typo.contains(char::is_whitespace)
        && corrections.starts_with(|character: char| character.is_ascii_lowercase())
}

/// The entry `line` holds, or `None` if it holds none.
///
/// A blank line and a comment are not entries and are not mistakes. Anything else must be a typo
/// and at least one correction, because a line that is neither is a line somebody meant to say
/// something with, and skipping it silently would leave them believing a word was covered.
fn entry_in(line: &str) -> Result<Option<(&str, &str)>, WordError> {
    let line = line.trim();

    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }

    let refuse = |reason: &'static str| WordError::corpus(Cow::Owned(String::from(line)), Cow::Borrowed(reason));

    let (typo, corrections) = line
        .split_once(SEPARATOR)
        .ok_or_else(|| refuse("an entry must say what the word should have been"))?;

    let typo = typo.trim();

    if typo.is_empty() {
        return Ok(None);
    }

    if typo.chars().any(char::is_whitespace) {
        return Err(refuse("a typo cannot contain whitespace, since no single word ever will"));
    }

    if corrections.split(SEPARATOR).all(|correction| correction.trim().is_empty()) {
        return Err(refuse("an entry must say what the word should have been"));
    }

    Ok(Some((typo, corrections)))
}

/// Builds the lookup table over every loaded corpus.
///
/// Cannot fail: every line was checked when its corpus was loaded, so a line that is not an entry
/// here is a blank line or a comment.
fn index(sources: &[Cow<'static, str>]) -> FxHashMap<CompactString, CompactString> {
    let bytes: usize = sources.iter().map(|source| source.len()).sum();

    let mut entries = FxHashMap::default();
    entries.reserve(bytes / BYTES_PER_ENTRY);

    for source in sources {
        for line in source.lines() {
            let Ok(Some((typo, corrections))) = entry_in(line) else {
                continue;
            };

            // A line already in the shape it is stored in — ASCII lowercase, unpadded, no empty
            // fields — is by far the common case, and taking it whole is what keeps a hundred
            // thousand entries from costing a hundred thousand allocations.
            if is_stored_form(typo, corrections) {
                let _unused = entries.insert(CompactString::new(typo), CompactString::new(corrections));
                continue;
            }

            let _unused = entries.insert(CompactString::new(case_fold_key(typo)), normalize(corrections));
        }
    }

    entries
}

/// Whether a line's two halves are already exactly what would be stored for them.
///
/// True when the typo is ASCII lowercase and every correction is non-empty and unpadded, which is
/// what the bundled corpus looks like when nobody has hand-edited it.
fn is_stored_form(typo: &str, corrections: &str) -> bool {
    let untouched = |field: &str| !field.is_empty() && field.trim() == field;

    typo.is_ascii() && !typo.chars().any(char::is_uppercase) && corrections.split(SEPARATOR).all(untouched)
}

/// Rewrites a hand-edited correction list into the form it is stored in.
fn normalize(corrections: &str) -> CompactString {
    let mut stored = CompactString::default();

    for correction in corrections.split(SEPARATOR).map(str::trim).filter(|field| !field.is_empty()) {
        if !stored.is_empty() {
            stored.push(SEPARATOR);
        }

        stored.push_str(correction);
    }

    stored
}

/// Writes `correction` in the case `word` was written in.
///
/// Only the two shapes a whole word can carry are honored — a leading capital, and every letter
/// capitalized — because they are the two that carry meaning: a word at the start of a sentence,
/// and a word in a heading or a constant. Anything else, including the interior capitals of
/// `recieveMessage`, is left as the corpus wrote it, since a correction that guessed at where the
/// capitals belonged would be a second edit nobody asked for.
fn recase(word: &str, correction: &str) -> String {
    let mut letters = word.chars().filter(|character| character.is_alphabetic());

    if !letters.next().is_some_and(char::is_uppercase) {
        return String::from(correction);
    }

    let mut rest = letters.peekable();

    if rest.peek().is_some() && rest.all(char::is_uppercase) {
        return correction.to_uppercase();
    }

    let mut characters = correction.chars();

    characters
        .next()
        .map_or_else(String::new, |first| first.to_uppercase().collect::<String>() + characters.as_str())
}
