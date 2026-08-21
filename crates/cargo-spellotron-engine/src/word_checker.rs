use crate::checker::{check_document_impl, check_document_into_impl, check_document_segments_into_impl};
use crate::{
    CheckOptions, CheckScratch, Corpus, Diagnostic, Dictionary, Document, Misspelling, Policy, Segment, SegmentKind, Span, Tokenizer,
    Verdict, Word,
};
use compact_str::CompactString;
#[cfg(test)]
use core::time::Duration;
use rustc_hash::FxHashMap;
#[cfg(test)]
use std::sync::WaitTimeoutResult;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// A reusable spelling engine composed from dictionaries, policy, tokenization, and corrections.
///
/// # Poison recovery
///
/// The internal suggestion cache uses a `Mutex` and recovers from poisoning: if a panic occurs
/// during suggestion computation, the lock is recovered via `PoisonError::into_inner` and the
/// partial entry is discarded. This is safe because the cache is write-idempotent — the same word
/// always produces the same suggestions from the immutable dictionary — and no partial result is
/// ever stored. Applications that use `catch_unwind` around checking can therefore continue using
/// the same `WordChecker` instance after a panic without observing stale or partial state.
///
/// ```
/// # use cargo_spellotron_engine::{WordChecker, Corpus, Dictionary, Policy, Span, Tokenizer};
/// # fn main() -> Result<(), cargo_spellotron_engine::WordError> {
/// let dictionary = Dictionary::new("SET UTF-8\n", "4\nthe\nparser\nreads\nfile\n")?;
/// let mut corpus = Corpus::new();
/// corpus.extend_from_text("fiel,file\n")?;
/// let checker = WordChecker::new(dictionary, Policy::default())
///     .with_corpus(corpus)
///     .with_tokenizer(Tokenizer::new());
/// let worker = checker.clone();
///
/// let found = worker.check_at("the parser reads a fiel", 100);
///
/// assert_eq!(found.len(), 1);
/// assert_eq!(found[0].word(), "fiel");
/// assert_eq!(found[0].span(), Span::new(119, 123));
/// assert!(worker.accepts("parser"));
/// assert!(worker.explain("parser").is_accepted());
/// assert_eq!(worker.dictionary().languages(), 1);
/// assert_eq!(worker.corpus().len(), 1);
/// assert_eq!(worker.policy().maximum_suggestions(), 5);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct WordChecker {
    state: Arc<CheckerState>,

    /// Shared suggestion cache, keyed by word; cloned handles reuse it.
    suggested: Arc<SuggestionCache>,
}

#[derive(Debug, Clone)]
struct CheckerState {
    dictionary: Dictionary,
    policy: Policy,
    tokenizer: Tokenizer,

    /// Known misspellings, consulted only after dictionary rejection.
    corpus: Corpus,
}

/// Maximum distinct words the suggestion cache remembers before eviction.
const CACHE_LIMIT: usize = 16_384;

/// How many entries to evict when the cache reaches its limit.
const EVICTION_BATCH: usize = CACHE_LIMIT / 4;

type Suggestions = Arc<[CompactString]>;

#[derive(Debug)]
struct SuggestionCache {
    entries: RwLock<FxHashMap<CompactString, SuggestionEntry>>,
    limit: usize,
}

#[derive(Debug)]
enum SuggestionEntry {
    Ready(Suggestions),
    InFlight(Arc<SuggestionFlight>),
}

#[derive(Debug)]
struct SuggestionFlight {
    state: Mutex<FlightState>,
    changed: Condvar,
}

#[derive(Debug)]
struct FlightState {
    outcome: FlightOutcome,

    #[cfg(test)]
    waiters: usize,
}

#[derive(Debug)]
enum FlightOutcome {
    Running,
    Ready(Suggestions),
    Retry,
}

enum CacheAction {
    Ready(Suggestions),
    Wait(Arc<SuggestionFlight>),
    Fill(Arc<SuggestionFlight>),
    Uncached,
}

struct PendingFill<'cache, 'word> {
    cache: &'cache SuggestionCache,
    word: &'word str,
    flight: Arc<SuggestionFlight>,
    published: bool,
}

/// The most hyphen-separated parts a run may have and still be judged as one compound.
///
/// Four is where English stops: `state-of-the-art` is a word and `foo-bar-baz-qux` is a slug, a
/// command line, or a kebab-case name. The limit matters because a part is allowed to pass on
/// weaker grounds than a word standing alone — a lone letter passes, and a prefix passes — so
/// without it a long enough chain of fragments would be waved through as though someone had
/// written a word. Past the limit each part is checked on its own.
const MAX_COMPOUND_PARTS: usize = 4;

/// The prefixes English hyphenates onto a word rather than writing as one.
///
/// A dictionary that happens to list one of these as a word makes its entry here redundant and
/// harmless. The ones that matter are those no dictionary lists — `pre`, `multi`, `pseudo`,
/// `quasi` — which a project can otherwise accept only by putting the fragment in its word list,
/// where it is then accepted everywhere, including where it is genuinely a typo.
///
/// Matched without regard to case, so that a heading's `Pre-Commit` reads as the same word its
/// paragraph writes in lower case.
const HYPHENATED_PREFIXES: &[&str] = &[
    "anti", "bi", "co", "counter", "cyber", "de", "extra", "hyper", "hypo", "inter", "intra", "macro", "meta", "micro", "mid", "mono",
    "multi", "neo", "non", "poly", "post", "pre", "pro", "proto", "pseudo", "quasi", "re", "semi", "sub", "super", "supra", "trans", "tri",
    "ultra", "un", "uni",
];

impl WordChecker {
    /// Creates a checker over `dictionary`, admitting whatever `policy` admits.
    ///
    /// See [`WordChecker`] for a complete construction and checking example.
    #[must_use]
    pub fn new(dictionary: Dictionary, policy: Policy) -> Self {
        Self {
            state: Arc::new(CheckerState {
                dictionary,
                policy,
                tokenizer: Tokenizer::new(),
                corpus: Corpus::new(),
            }),
            suggested: Arc::new(SuggestionCache::new(CACHE_LIMIT)),
        }
    }

    /// Consults `corpus` for words the dictionary rejects.
    ///
    /// See [`Corpus`] for loading corrections and [`WordChecker`] for checking with them.
    #[must_use]
    pub fn with_corpus(mut self, corpus: Corpus) -> Self {
        Arc::make_mut(&mut self.state).corpus = corpus;
        self
    }

    /// The corpus of known misspellings being consulted.
    ///
    /// See [`WordChecker`] for a configured-corpus example.
    #[must_use]
    pub fn corpus(&self) -> &Corpus {
        &self.state.corpus
    }

    /// Replaces the tokenizer.
    ///
    /// See [`Tokenizer`] for available behavior and [`WordChecker`] for composition.
    #[must_use]
    pub fn with_tokenizer(mut self, tokenizer: Tokenizer) -> Self {
        Arc::make_mut(&mut self.state).tokenizer = tokenizer;
        self
    }

    /// The policy in force.
    ///
    /// See [`WordChecker`] for an accessor example.
    #[must_use]
    pub fn policy(&self) -> &Policy {
        &self.state.policy
    }

    /// The dictionary being consulted.
    ///
    /// See [`WordChecker`] for an accessor example.
    #[must_use]
    pub fn dictionary(&self) -> &Dictionary {
        &self.state.dictionary
    }

    /// Checks `text`, with spans relative to the start of `text`.
    ///
    /// See [`WordChecker`] for the offset-aware form and complete result inspection.
    #[must_use]
    pub fn check(&self, text: &str) -> Vec<Misspelling> {
        self.check_at(text, 0)
    }

    /// Checks `text`, with spans relative to `base`.
    ///
    /// `base` is the offset of `text` within the file it was extracted from, so the spans coming
    /// back point into the original source rather than into the fragment.
    ///
    /// See [`WordChecker`] for a base-offset example.
    #[must_use]
    pub fn check_at(&self, text: &str, base: usize) -> Vec<Misspelling> {
        let mut found = Vec::new();
        self.check_into(text, base, &mut found, &mut Vec::new(), &mut Vec::new());
        found
    }

    /// Checks `text` into caller-owned buffers.
    ///
    /// The buffers are the point: checking a large tree means checking hundreds of thousands of
    /// small fragments, and an allocation per fragment is the difference between a tool that runs
    /// on every save and one that runs in CI only.
    ///
    /// # Examples
    ///
    /// ```
    /// use cargo_spellotron_engine::{WordChecker, Dictionary, Misspelling, Policy, Word};
    ///
    /// let dictionary = Dictionary::new("SET UTF-8\n", "1\nfile\n")?;
    /// let checker = WordChecker::new(dictionary, Policy::default());
    /// let mut found: Vec<Misspelling> = Vec::new();
    /// let mut words: Vec<Word<'_>> = Vec::new();
    /// let mut suggestions = Vec::new();
    ///
    /// checker.check_into("fiel", 40, &mut found, &mut words, &mut suggestions);
    /// assert_eq!(found[0].span().start, 40);
    ///
    /// found.clear();
    /// checker.check_into("file", 80, &mut found, &mut words, &mut suggestions);
    /// assert!(found.is_empty());
    /// # Ok::<(), cargo_spellotron_engine::WordError>(())
    /// ```
    pub fn check_into<'a>(
        &self,
        text: &'a str,
        base: usize,
        found: &mut Vec<Misspelling>,
        words: &mut Vec<Word<'a>>,
        suggestions: &mut Vec<String>,
    ) {
        words.clear();
        self.state.tokenizer.tokenize_into(text, base, words);

        for word in words.iter() {
            // Acceptance includes the allow list, so carrying shape admission straight into it
            // avoids looking up and case-folding the same ordinary token twice.
            if !self.policy().admits_shape(word) || self.accepts(word.text()) {
                continue;
            }

            if self.accepts_in_context(text, base, word) {
                continue;
            }

            if let Some(expected) = self.expected_casing(word.text()) {
                found.push(Misspelling::miscapitalized(word.text(), word.span(), &expected));
                continue;
            }

            // The corpus before the suggestion search, because a hit makes the search moot: it
            // already holds the answer the search would be guessing at, and the search is the
            // most expensive thing a run does.
            if let Some(corrections) = self.corpus().corrections(word.text()) {
                found.push(Misspelling::corrected(word.text(), word.span(), &corrections));
                continue;
            }

            suggestions.clear();
            self.suggest_into(word.text(), suggestions);

            found.push(Misspelling::new(word.text(), word.span(), suggestions));
        }
    }

    /// Whether `word` came out of a longer run that is acceptable as it was written.
    ///
    /// The tokenizer breaks `mother-in-law` into three words and `MacOS` into two, and both are
    /// right: a compound nobody lists is still checkable component by component, and `well-knwon`
    /// should be reported on the half that is wrong. But a run that *is* listed whole is then
    /// never looked up in the form it was written, and the only way to accept it would be to list
    /// each component separately — which also accepts them everywhere else, and which for `MacOS`
    /// means accepting the word `Mac` throughout the project.
    ///
    /// That last case is the one that matters most, because a word list entry carrying capitals
    /// exists precisely to pin a spelling such as `MacOS`, `GitHub`, or `LaTeX`, and an entry that
    /// silently never matches is worse than no feature at all.
    ///
    /// A run the lists do not hold whole may still be a hyphenated compound, in which case the
    /// part `word` came out of is what decides it, as [`WordChecker::accepts_compound_part`] explains.
    ///
    /// The run is recovered from the source text rather than carried on the word, because the
    /// tokenizer's job is to say what the words are and this is a question about what lay between
    /// and around them. It is asked only of words that have already failed, so the common path
    /// never pays for it.
    fn accepts_in_context(&self, text: &str, base: usize, word: &Word<'_>) -> bool {
        let Some((run, at)) = surrounding_run(text, base, word.span()) else {
            return false;
        };

        self.accepts(run) || self.accepts_compound_part(run, at)
    }

    /// Whether the word at byte `at` of `run` sits in a part of a compound that is itself a word.
    ///
    /// A hyphenated compound is judged part by part rather than letter by letter, because its
    /// parts are what a reader wrote and what a fix would have to rewrite. Each part is a word
    /// when the dictionary or the word list knows it, when the policy would not have looked it up
    /// standing alone, or — in any position but the last — when it is one of the prefixes English
    /// hyphenates onto a word rather than writing as one.
    ///
    /// That last source is what makes the rule worth having. A dictionary in Hunspell's format
    /// already breaks a compound at its hyphens, so `non-trivial`, `re-run` and `well-known` are
    /// accepted whole before this is ever asked; what is left over is `pre-commit` and its
    /// relatives, whose leading part is a prefix no dictionary lists on its own. Accepting it here
    /// rather than in the project's word list is the difference between accepting `pre` in front
    /// of a word and accepting it everywhere, including where it is a typo for `per`.
    ///
    /// Judging the part rather than the whole compound is what keeps the finding useful when a
    /// compound is wrong: `pre-comit` reports `comit` alone, which is the word a fix rewrites and
    /// the text an editor underlines, and says nothing about the prefix, which is not what is
    /// wrong with it.
    ///
    /// Asked only of a word that has already failed every cheaper test, so an ordinary run pays
    /// nothing for it.
    fn accepts_compound_part(&self, run: &str, at: usize) -> bool {
        let parts = run.split('-').count();

        // An empty part means a hyphen with nothing on one side of it, which is punctuation
        // rather than a compound: `pre- commit` is a dash and two words.
        if !(2..=MAX_COMPOUND_PARTS).contains(&parts) || run.split('-').any(str::is_empty) {
            return false;
        }

        run.split('-')
            .enumerate()
            .scan(0usize, |start, (index, part)| {
                let from = *start;
                *start = from.saturating_add(part.len()).saturating_add(1);

                Some((index, from, part))
            })
            .find(|&(_, from, part)| at >= from && at < from.saturating_add(part.len()))
            .is_some_and(|(index, _, part)| self.accepts_part(part, index.saturating_add(1) < parts))
    }

    /// Whether one part of a hyphenated compound is a word, `leading` if another part follows it.
    fn accepts_part(&self, part: &str, leading: bool) -> bool {
        // A part the policy declines to look up standing alone cannot be what is wrong with the
        // compound. This is deliberately what decides `e-mail` and `x-ray`: a single letter has no
        // spelling to get wrong, the checker already refuses to judge one, and refusing the
        // compound over it would report `mail` and `ray`, which are spelled correctly.
        if !self.policy().admits(&Word::new(part, Span::new(0, part.len()))) {
            return true;
        }

        self.accepts(part) || (leading && HYPHENATED_PREFIXES.iter().any(|prefix| part.eq_ignore_ascii_case(prefix)))
    }

    /// The capitalization `word` should have had, if it is known under exactly one other casing.
    ///
    /// Two sources, answering slightly different questions. The word list is asked first and can
    /// answer in either direction, because an entry such as `GitHub` or `iPhone` records a
    /// spelling a project has deliberately chosen. The dictionary is then asked whether the word
    /// is one it knows only capitalized — `paris`, `english`, `tuesday` — which it can only be
    /// asked by trying the forms, since a dictionary answers questions rather than listing itself.
    ///
    /// The lowercase form is deliberately not tried against the dictionary: Hunspell already
    /// accepts the capitalized and upper-cased forms of a lowercase entry, so a word that reaches
    /// here and has a known lower-case form is a case the dictionary has explicitly refused.
    #[must_use]
    fn expected_casing(&self, word: &str) -> Option<CompactString> {
        if let Some(entry) = self.policy().allowed_words().expected_casing(word) {
            return Some(CompactString::new(entry));
        }

        [capitalized(word), CompactString::new(word.to_uppercase())]
            .into_iter()
            .find(|candidate| candidate != word && self.dictionary().check(candidate))
    }

    /// Checks a document with borrowed options.
    ///
    /// This form is useful to applications that already cache configured
    /// [`WordChecker`] instances. Most callers should use [`Checker`](crate::Checker).
    ///
    /// See [`WordChecker`] for a complete example.
    #[must_use]
    pub fn check_document(&self, document: Document<'_>, options: CheckOptions<'_>) -> Vec<Diagnostic> {
        check_document_impl(self, document, options)
    }

    /// Checks a document into caller-owned output while reusing caller-owned scratch.
    ///
    /// `observe` sees every shape-admitted token in a selected segment, including words accepted by
    /// an allow list. Inline suppressions are applied before the callback, so applications can
    /// derive higher-domain findings from this token stream without extracting, tokenizing, or
    /// interpreting directives a second time. Observed values are never added to the spelling
    /// diagnostics.
    ///
    /// This extracts the segments from the document's language and then defers to
    /// [`WordChecker::check_document_segments_into`]; a caller that has already selected the spans
    /// to check can call that function directly.
    ///
    /// See [`WordChecker`] for a complete example.
    pub fn check_document_into(
        &self,
        document: Document<'_>,
        options: CheckOptions<'_>,
        scratch: &mut CheckScratch,
        diagnostics: &mut Vec<Diagnostic>,
        observe: impl FnMut(SegmentKind, &Word<'_>),
    ) {
        check_document_into_impl(self, document, options, scratch, diagnostics, observe);
    }

    /// Checks pre-extracted segments of `source` into caller-owned output, reusing caller-owned
    /// scratch.
    ///
    /// This is the same pipeline as [`WordChecker::check_document_into`] with the extraction step
    /// lifted out: the caller supplies the segments — their spans must be verbatim byte ranges into
    /// `source`, exactly as an extractor would produce — and everything downstream (tokenizing,
    /// policy, dictionary, corrections, suppressions, `[sic]`, arbitration) is identical.
    ///
    /// See [`WordChecker`] for a complete example.
    pub fn check_document_segments_into(
        &self,
        source: &str,
        segments: &[Segment],
        options: CheckOptions<'_>,
        scratch: &mut CheckScratch,
        diagnostics: &mut Vec<Diagnostic>,
        observe: impl FnMut(SegmentKind, &Word<'_>),
    ) {
        check_document_segments_into_impl(self, source, segments, options, scratch, diagnostics, observe);
    }

    /// Why `word` would be accepted or reported, without checking anything around it.
    ///
    /// This walks the same rules as [`WordChecker::check_into`], in the same order, and stops at the
    /// one that decides. Two rules it cannot apply are the ones that need the surrounding text:
    /// a word is not tested for membership of a compound here, and directives in the source are
    /// not read. Both only ever accept, so a verdict of [`Verdict::Unknown`] means the word is
    /// reportable *somewhere*, not that it is reported everywhere.
    ///
    /// See [`WordChecker`] for an explanation example and [`Verdict`] for inspection.
    #[must_use]
    pub fn explain(&self, word: &str) -> Verdict {
        let token = Word::new(word, Span::new(0, word.len()));

        if token.char_len() < self.policy().minimum_word_length() {
            return Verdict::TooShort {
                min_length: self.policy().minimum_word_length(),
            };
        }

        if self.policy().skips_acronyms() && token.is_all_caps() {
            return Verdict::AllCaps;
        }

        if self.policy().skips_words_with_digits() && token.has_digit() {
            return Verdict::HasDigit;
        }

        if self.policy().allowed_words().contains(word) {
            return Verdict::Allowed;
        }

        if self.accepts(word) {
            return Verdict::Known;
        }

        if let Some(expected) = self.expected_casing(word) {
            return Verdict::Miscapitalized {
                expected: expected.to_string(),
            };
        }

        if let Some(corrections) = self.corpus().corrections(word) {
            return Verdict::KnownMisspelling { corrections };
        }

        let mut suggestions = Vec::new();
        self.suggest_into(word, &mut suggestions);

        Verdict::Unknown { suggestions }
    }

    /// What `word` might have been, best first, appended to `out`.
    ///
    /// Answers from the cache shared by cloned handles, because repeated unknown words cannot have
    /// different suggestions.
    ///
    /// See [`Dictionary::suggest`] for the append-and-limit behavior used here.
    pub fn suggest_into(&self, word: &str, out: &mut Vec<String>) {
        if self.policy().maximum_suggestions() == 0 {
            return;
        }

        let suggestions = self.suggested.get_or_fill(word, &|| {
            let mut fresh = Vec::new();
            self.dictionary().suggest(word, self.policy().maximum_suggestions(), &mut fresh);

            fresh.into_iter().map(CompactString::new).collect::<Vec<_>>().into()
        });

        out.extend(suggestions.iter().map(|suggestion| String::from(suggestion.as_str())));
    }

    /// Whether the dictionary recognizes `word`.
    ///
    /// The possessive is handled here rather than in the tokenizer, because whether `parser's`
    /// needs splitting depends on the dictionary: some list the possessive form and some do not,
    /// and stripping it unconditionally would move the span of every such diagnostic off the
    /// word the reader is looking at.
    ///
    /// See [`WordChecker`] for a direct acceptance example.
    #[must_use]
    pub fn accepts(&self, word: &str) -> bool {
        // The allow list is consulted here as well as in the policy, which skips such words before
        // they are ever looked up. The duplication is deliberate: this predicate is what callers
        // ask when they want to know whether a word is acceptable, and an answer that depended on
        // which of two paths the caller happened to take would be a trap.
        if self.policy().allowed_words().contains(word) || self.dictionary().check(word) {
            return true;
        }

        possessive_stem(word).is_some_and(|stem| self.policy().allowed_words().contains(stem) || self.dictionary().check(stem))
    }
}

impl SuggestionCache {
    fn new(limit: usize) -> Self {
        Self {
            entries: RwLock::new(FxHashMap::default()),
            limit,
        }
    }

    fn get_or_fill(&self, word: &str, fill: &dyn Fn() -> Suggestions) -> Suggestions {
        loop {
            match self.action(word) {
                CacheAction::Ready(suggestions) => return suggestions,
                CacheAction::Wait(flight) => {
                    if let Some(suggestions) = flight.wait() {
                        return suggestions;
                    }
                }
                CacheAction::Fill(flight) => {
                    let mut pending = PendingFill::new(self, word, Arc::clone(&flight));
                    let suggestions = fill();

                    self.publish(word, &flight, Arc::clone(&suggestions));
                    pending.published = true;

                    return suggestions;
                }
                CacheAction::Uncached => return fill(),
            }
        }
    }

    fn action(&self, word: &str) -> CacheAction {
        // Read-scalable fast path: most calls hit an already-cached word.
        {
            let entries = read_recover(&self.entries);
            if let Some(entry) = entries.get(word) {
                return match entry {
                    SuggestionEntry::Ready(suggestions) => CacheAction::Ready(Arc::clone(suggestions)),
                    SuggestionEntry::InFlight(flight) => CacheAction::Wait(Arc::clone(flight)),
                };
            }
        }

        // Slow path: acquire write lock.
        let mut entries = write_recover(&self.entries);

        // Double-check: another thread may have inserted while we waited for the write lock.
        if let Some(entry) = entries.get(word) {
            return match entry {
                SuggestionEntry::Ready(suggestions) => CacheAction::Ready(Arc::clone(suggestions)),
                SuggestionEntry::InFlight(flight) => CacheAction::Wait(Arc::clone(flight)),
            };
        }

        if entries.len() >= self.limit {
            // Bounded eviction: remove a batch of entries to make room, instead of
            // permanently refusing to cache any further words.
            let to_evict = EVICTION_BATCH.min(entries.len());
            let keys: Vec<CompactString> = entries
                .keys()
                .filter(|k| !matches!(entries.get(*k), Some(SuggestionEntry::InFlight(_))))
                .take(to_evict)
                .cloned()
                .collect();
            for key in &keys {
                let _ = entries.remove(key);
            }

            if entries.len() >= self.limit {
                return CacheAction::Uncached;
            }
        }

        let flight = Arc::new(SuggestionFlight::new());
        let _ = entries.insert(CompactString::new(word), SuggestionEntry::InFlight(Arc::clone(&flight)));
        drop(entries);

        CacheAction::Fill(flight)
    }

    fn publish(&self, word: &str, flight: &Arc<SuggestionFlight>, suggestions: Suggestions) {
        let mut entries = write_recover(&self.entries);

        if let Some(entry) = entries.get_mut(word)
            && matches!(entry, SuggestionEntry::InFlight(current) if Arc::ptr_eq(current, flight))
        {
            *entry = SuggestionEntry::Ready(Arc::clone(&suggestions));
        }

        drop(entries);
        flight.complete(suggestions);
    }

    fn abandon(&self, word: &str, flight: &Arc<SuggestionFlight>) {
        let mut entries = write_recover(&self.entries);
        let remove = matches!(entries.get(word), Some(SuggestionEntry::InFlight(current)) if Arc::ptr_eq(current, flight));

        if remove {
            let _ = entries.remove(word);
        }

        drop(entries);
        flight.retry();
    }

    /// Blocks the calling thread until `expected` callers are parked waiting on `word`'s
    /// in-flight suggestion, used only to make concurrent tests deterministic.
    ///
    /// The panics inside exist purely to turn a broken test into a clear failure rather than a
    /// silent hang or race; a correctly synchronized test never reaches them.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn wait_for_waiters(&self, word: &str, expected: usize) {
        use std::time::Instant;

        let flight = {
            let entries = read_recover(&self.entries);
            let Some(SuggestionEntry::InFlight(flight)) = entries.get(word) else {
                panic!("`{word}` has no in-flight suggestion");
            };

            let flight = Arc::clone(flight);
            drop(entries);
            flight
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = lock_recover(&flight.state);

        while state.waiters < expected {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!("only {} of {expected} callers waited for `{word}`", state.waiters);
            };

            let (next, timeout) = wait_timeout_recover(&flight.changed, state, remaining);
            state = next;

            assert!(
                !timeout.timed_out() || state.waiters >= expected,
                "only {} of {expected} callers waited for `{word}`",
                state.waiters
            );
        }

        drop(state);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        read_recover(&self.entries).len()
    }
}

impl SuggestionFlight {
    const fn new() -> Self {
        Self {
            state: Mutex::new(FlightState {
                outcome: FlightOutcome::Running,

                #[cfg(test)]
                waiters: 0,
            }),
            changed: Condvar::new(),
        }
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn wait(&self) -> Option<Suggestions> {
        let mut state = lock_recover(&self.state);

        loop {
            match &state.outcome {
                FlightOutcome::Ready(suggestions) => return Some(Arc::clone(suggestions)),
                FlightOutcome::Retry => return None,
                FlightOutcome::Running => {
                    #[cfg(test)]
                    {
                        state.waiters = state.waiters.saturating_add(1);
                        self.changed.notify_all();
                    }

                    state = wait_recover(&self.changed, state);

                    #[cfg(test)]
                    {
                        state.waiters = state.waiters.saturating_sub(1);
                    }
                }
            }
        }
    }

    fn complete(&self, suggestions: Suggestions) {
        let mut state = lock_recover(&self.state);
        state.outcome = FlightOutcome::Ready(suggestions);
        drop(state);
        self.changed.notify_all();
    }

    fn retry(&self) {
        let mut state = lock_recover(&self.state);
        state.outcome = FlightOutcome::Retry;
        drop(state);
        self.changed.notify_all();
    }
}

impl<'cache, 'word> PendingFill<'cache, 'word> {
    const fn new(cache: &'cache SuggestionCache, word: &'word str, flight: Arc<SuggestionFlight>) -> Self {
        Self {
            cache,
            word,
            flight,
            published: false,
        }
    }
}

impl Drop for PendingFill<'_, '_> {
    fn drop(&mut self) {
        if !self.published {
            self.cache.abandon(self.word, &self.flight);
        }
    }
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_recover<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write_recover<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

fn wait_recover<'a, T>(condition: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condition.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
fn wait_timeout_recover<'a, T>(condition: &Condvar, guard: MutexGuard<'a, T>, timeout: Duration) -> (MutexGuard<'a, T>, WaitTimeoutResult) {
    condition.wait_timeout(guard, timeout).unwrap_or_else(PoisonError::into_inner)
}

/// `word` with its first character upper-cased and the rest left alone.
///
/// The rest is left alone rather than lower-cased so that `iPhone` asked about as `IPhone` is not
/// silently flattened, and so that the only difference between the candidate and the word is the
/// one being tested.
fn capitalized(word: &str) -> CompactString {
    let mut characters = word.chars();

    characters.next().map_or_else(CompactString::default, |first| {
        let mut out = CompactString::default();
        out.extend(first.to_uppercase());
        out.push_str(characters.as_str());
        out
    })
}

/// The run `span` was carved out of, or `None` if there is nothing more to it than the word.
///
/// `span` is measured from `base`, the offset of `text` in the file it came from. A run reaches
/// over the characters that hold an identifier or a compound together — letters, digits, `_`, and
/// `-` — and stops at everything else, so `well-known` and `MacOS` grow while the dash in
/// `see -- below` and the space in `mother in law` do not. The result is `None` when the run
/// turned out to be the word itself, which saves the caller a lookup it has already made.
///
/// The offset returned beside the run is where the word starts within it, which is what lets a
/// compound be judged on the part the word came out of rather than on all of them.
fn surrounding_run(text: &str, base: usize, span: Span) -> Option<(&str, usize)> {
    let word = span.start.checked_sub(base)?;
    let end = span.end.checked_sub(base)?;

    let head = text.get(..word)?;
    let start = head.trim_end_matches(joins_a_run).len();

    let tail = text.get(end..)?;
    let end = text.len().saturating_sub(tail.trim_start_matches(joins_a_run).len());

    let run = text.get(start..end)?;

    (run.len() > span.len()).then_some((run, word.saturating_sub(start)))
}

/// Whether `character` keeps the text on either side of it in one run.
fn joins_a_run(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '-'
}

/// The stem of a possessive, if `word` is one.
fn possessive_stem(word: &str) -> Option<&str> {
    let stem = word
        .strip_suffix("'s")
        .or_else(|| word.strip_suffix("\u{2019}s"))
        .or_else(|| word.strip_suffix("'S"))
        .or_else(|| word.strip_suffix("\u{2019}S"))?;

    (!stem.is_empty()).then_some(stem)
}

#[cfg(test)]
mod tests {
    use super::{PendingFill, SuggestionCache, SuggestionFlight, Suggestions, WordChecker, surrounding_run};
    use crate::{Corpus, Dictionary, Policy, Span, Tokenizer};
    use compact_str::CompactString;
    use core::{
        cell::Cell,
        panic::AssertUnwindSafe,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use std::{
        panic::{catch_unwind, resume_unwind},
        sync::{Arc, mpsc},
        thread,
    };

    fn checker() -> WordChecker {
        let dictionary = Dictionary::new("SET UTF-8\n", "2\nfile\nname\n").expect("fixture dictionary");
        WordChecker::new(dictionary, Policy::default())
    }

    #[test]
    fn cloned_checkers_share_engine_state_and_suggestion_cache() {
        let checker = checker();
        let cloned = checker.clone();

        assert!(Arc::ptr_eq(&checker.state, &cloned.state));
        assert!(Arc::ptr_eq(&checker.suggested, &cloned.suggested));

        checker.suggest_into("fiel", &mut Vec::new());

        assert_eq!(cloned.suggested.len(), 1);
    }

    #[test]
    fn configuring_a_clone_is_copy_on_write_and_keeps_the_valid_cache() {
        let checker = checker();
        let mut corpus = Corpus::new();
        corpus.extend_from_text("fiel,file\n").expect("fixture corpus");

        let with_corpus = checker.clone().with_corpus(corpus);
        let with_tokenizer = checker.clone().with_tokenizer(Tokenizer::new().with_split_identifiers(false));

        assert!(checker.corpus().is_empty());
        assert_eq!(with_corpus.corpus().len(), 1);
        assert_eq!(checker.state.tokenizer, Tokenizer::new());
        assert_eq!(with_tokenizer.state.tokenizer, Tokenizer::new().with_split_identifiers(false));
        assert!(!Arc::ptr_eq(&checker.state, &with_corpus.state));
        assert!(!Arc::ptr_eq(&checker.state, &with_tokenizer.state));
        assert!(Arc::ptr_eq(&checker.suggested, &with_corpus.suggested));
        assert!(Arc::ptr_eq(&checker.suggested, &with_tokenizer.suggested));
    }

    #[test]
    fn concurrent_misses_for_one_word_run_one_fill() {
        let cache = Arc::new(SuggestionCache::new(8));
        let fills = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);

        let generator_cache = Arc::clone(&cache);
        let generator_fills = Arc::clone(&fills);
        let generator = thread::spawn(move || {
            generator_cache.get_or_fill("fiel", &|| {
                let _ = generator_fills.fetch_add(1, Ordering::SeqCst);
                started_tx.send(()).expect("the test is waiting for the fill");
                release_rx.recv().expect("the test releases the fill");
                suggestions("file")
            })
        });

        started_rx.recv().expect("the fill starts");

        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let fills = Arc::clone(&fills);

                thread::spawn(move || {
                    let called = Cell::new(false);
                    let fallback = || {
                        called.set(true);
                        let _ = fills.fetch_add(1, Ordering::SeqCst);
                        suggestions("duplicate")
                    };
                    let _probe = fallback();
                    called.set(false);
                    let _ = fills.fetch_sub(1, Ordering::SeqCst);
                    let result = cache.get_or_fill("fiel", &fallback);
                    (result, called.get())
                })
            })
            .collect();

        cache.wait_for_waiters("fiel", waiters.len());
        release_tx.send(()).expect("the generator is waiting");

        assert_eq!(
            generator.join().expect("the generator returns").as_ref(),
            suggestions("file").as_ref()
        );

        for waiter in waiters {
            let (result, called) = waiter.join().expect("the waiter returns");
            assert_eq!(result.as_ref(), suggestions("file").as_ref());
            assert!(!called, "a waiting caller must not generate another value");
        }

        assert_eq!(fills.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn distinct_words_fill_while_another_word_is_blocked() {
        let cache = Arc::new(SuggestionCache::new(8));
        let (first_started_tx, first_started_rx) = mpsc::sync_channel(0);
        let (first_release_tx, first_release_rx) = mpsc::sync_channel(0);

        let first_cache = Arc::clone(&cache);
        let first = thread::spawn(move || {
            first_cache.get_or_fill("fiel", &|| {
                first_started_tx.send(()).expect("the test is waiting");
                first_release_rx.recv().expect("the test releases the fill");
                suggestions("file")
            })
        });

        first_started_rx.recv().expect("the first fill starts");

        let (second_started_tx, second_started_rx) = mpsc::sync_channel(0);
        let second_cache = Arc::clone(&cache);
        let second = thread::spawn(move || {
            second_cache.get_or_fill("nmae", &|| {
                second_started_tx.send(()).expect("the test is waiting");
                suggestions("name")
            })
        });

        let second_started = second_started_rx.recv_timeout(Duration::from_secs(5));
        first_release_tx.send(()).expect("the first fill is waiting");

        assert!(second_started.is_ok(), "the second key was blocked by the first key");
        assert_eq!(first.join().expect("the first fill returns").as_ref(), suggestions("file").as_ref());
        assert_eq!(
            second.join().expect("the second fill returns").as_ref(),
            suggestions("name").as_ref()
        );
    }

    #[test]
    fn a_panicking_fill_wakes_waiters_and_allows_retry() {
        let cache = Arc::new(SuggestionCache::new(8));
        let fills = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);

        let panicking_cache = Arc::clone(&cache);
        let panicking_fills = Arc::clone(&fills);
        let panicking = thread::spawn(move || {
            panicking_cache.get_or_fill("fiel", &|| {
                let _ = panicking_fills.fetch_add(1, Ordering::SeqCst);
                started_tx.send(()).expect("the test is waiting");
                release_rx.recv().expect("the test releases the fill");
                resume_unwind(Box::new(String::from("deliberate fill panic")));
            })
        });

        started_rx.recv().expect("the panicking fill starts");

        let retrying_cache = Arc::clone(&cache);
        let retrying_fills = Arc::clone(&fills);
        let retrying = thread::spawn(move || {
            retrying_cache.get_or_fill("fiel", &|| {
                let _ = retrying_fills.fetch_add(1, Ordering::SeqCst);
                suggestions("file")
            })
        });

        cache.wait_for_waiters("fiel", 1);
        release_tx.send(()).expect("the panicking fill is waiting");

        let _panic = panicking.join().expect_err("the first fill deliberately panics");
        assert_eq!(retrying.join().expect("a waiter retries").as_ref(), suggestions("file").as_ref());

        let called = Cell::new(false);
        let fallback = || {
            called.set(true);
            let _ = fills.fetch_add(1, Ordering::SeqCst);
            suggestions("duplicate")
        };
        let _probe = fallback();
        called.set(false);
        let _ = fills.fetch_sub(1, Ordering::SeqCst);
        let cached = cache.get_or_fill("fiel", &fallback);

        assert_eq!(cached.as_ref(), suggestions("file").as_ref());
        assert!(!called.get(), "the cached value must bypass the fallback");
        assert_eq!(fills.load(Ordering::SeqCst), 2);
    }

    #[test]
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the guard must stay held while unwinding to exercise mutex poison recovery"
    )]
    fn a_poisoned_cache_lock_recovers() {
        let cache = SuggestionCache::new(2);

        let poisoned = catch_unwind(AssertUnwindSafe(|| {
            let entries = super::write_recover(&cache.entries);
            assert!(entries.is_empty());
            resume_unwind(Box::new(String::from("deliberate cache poison")));
        }));

        let _panic = poisoned.expect_err("the closure deliberately poisons the cache");
        assert_eq!(
            cache.get_or_fill("fiel", &|| suggestions("file")).as_ref(),
            suggestions("file").as_ref()
        );
    }

    #[test]
    fn the_cache_stays_bounded_with_eviction() {
        let cache = SuggestionCache::new(2);

        let _ = cache.get_or_fill("one", &|| suggestions("first"));
        let _ = cache.get_or_fill("two", &|| suggestions("second"));
        // With eviction, the third word triggers an eviction batch rather than
        // being permanently uncached. The cache stays bounded.
        let _ = cache.get_or_fill("three", &|| suggestions("third"));

        assert!(cache.len() <= 2);
        // The newly inserted word should be cached after eviction.
        let cached = cache.get_or_fill("three", &|| suggestions("should not be called"));
        assert_eq!(cached.as_ref(), suggestions("third").as_ref());
    }

    #[test]
    fn the_production_suggestion_cache_limit_is_pinned() {
        assert_eq!(super::CACHE_LIMIT, 16_384);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn stale_flights_cannot_publish_or_abandon_another_fill() {
        let cache = SuggestionCache::new(2);
        let flight = Arc::new(SuggestionFlight::new());
        let _previous =
            super::write_recover(&cache.entries).insert(CompactString::new("fiel"), super::SuggestionEntry::InFlight(Arc::clone(&flight)));
        let stale = Arc::new(SuggestionFlight::new());

        cache.publish("fiel", &stale, suggestions("stale"));
        cache.abandon("fiel", &stale);
        assert_eq!(cache.len(), 1);

        cache.publish("fiel", &flight, suggestions("file"));
        let fallback = || suggestions("unexpected");
        let _probe = fallback();
        let cached = cache.get_or_fill("fiel", &fallback);
        assert_eq!(cached.as_ref(), suggestions("file").as_ref());
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn dropping_a_published_fill_does_not_abandon_it() {
        let cache = SuggestionCache::new(2);
        let flight = Arc::new(SuggestionFlight::new());
        let mut pending = PendingFill::new(&cache, "fiel", Arc::clone(&flight));
        pending.published = true;

        drop(pending);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn surrounding_runs_reject_invalid_spans_and_find_joined_text() {
        assert_eq!(surrounding_run("well-known", 1, Span::new(0, 4)), None);
        assert_eq!(surrounding_run("well-known", 2, Span::new(3, 1)), None);
        assert_eq!(surrounding_run("word", 0, Span::new(5, 5)), None);
        assert_eq!(surrounding_run("word", 0, Span::new(1, 5)), None);
        assert_eq!(surrounding_run("abc def", 0, Span::new(4, 1)), None);
        assert_eq!(surrounding_run("well-known", 0, Span::new(5, 10)), Some(("well-known", 5)));
    }

    fn suggestions(word: &str) -> Suggestions {
        vec![CompactString::new(word)].into()
    }
}
