use super::entry::Entry;
use super::entry::{fingerprint, line_at};
use crate::Error;
use crate::IoOperation;
use crate::path;
use crate::profile::relative_to;
use crate::report::Finding;
use camino::{Utf8Path, Utf8PathBuf};
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::{HashMap, HashSet};
use std::fs;

/// The findings a project has agreed to carry.
///
/// A mature codebase gets hundreds of findings on its first run, so adopting the tool means either
/// fixing all of them before the first green build or wiring it up so that it cannot fail. Both
/// are unattractive enough that most teams do neither, which is how a checker comes to be
/// evaluated and then dropped. A baseline is the way out: freeze what is there today, fail only on
/// what is new, and work the frozen set down at leisure.
///
/// # What an entry is keyed by
///
/// The file, the word, a fingerprint of the line the word sits on, and which repeated occurrence
/// it is — deliberately **not** the line number. A line number changes under every unrelated edit
/// above it, so a baseline keyed by one is stale the moment anybody adds an import.
///
/// Keying on the line's text gives the two behaviors that make a baseline usable: moving code
/// around does not resurrect a finding, and editing the text around a misspelling does. The second
/// is the point. Touching the line is when the author is looking at it, which is exactly when they
/// should be asked about what is on it.
#[derive(Debug)]
pub struct Baseline {
    /// What the recorded paths are relative to.
    root: Utf8PathBuf,

    /// What is frozen, in the order the file listed it.
    entries: Vec<Entry>,

    /// Where each entry lives, for the lookup that happens once per finding.
    index: HashMap<Entry, usize>,

    /// Whether each entry was matched by this run, so that entries nobody needs any more can be
    /// named. Atomic rather than a plain `bool` because a match is recorded through a shared
    /// reference, and because staying `Sync` leaves the option of consulting the baseline from
    /// inside the checking threads open.
    seen: Vec<AtomicBool>,
}

impl Baseline {
    /// A baseline holding nothing, which withdraws nothing.
    #[must_use]
    pub(crate) fn empty(root: Utf8PathBuf) -> Self {
        Self {
            root,
            entries: Vec::new(),
            index: HashMap::new(),
            seen: Vec::new(),
        }
    }

    /// Reads a baseline from the text of a baseline file.
    ///
    /// # Errors
    ///
    /// Fails if a line is not a baseline entry, naming `path` and the line number. A baseline that
    /// is quietly half-read is worse than one that is refused: it would withdraw some findings and
    /// not others, and nothing about the run would say which.
    pub fn parse(text: &str, path: &Utf8Path, root: Utf8PathBuf) -> Result<Self, Error> {
        let mut baseline = Self::empty(root);

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();

            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let entry = Entry::parse(line).ok_or_else(|| Error::Config {
                path: path.to_owned(),
                detail: format!(
                    "line {}: expected `<path> <word> <fingerprint> [#occurrence]`, found `{line}`",
                    number + 1
                ),
            })?;

            baseline.push(entry);
        }

        Ok(baseline)
    }

    /// Reads the baseline at `path`, or nothing at all if there is no file there.
    ///
    /// A missing file is not an error, because a project that has never run `spellotron baseline`
    /// has no baseline and that is the ordinary case.
    ///
    /// # Errors
    ///
    /// Fails if the file exists and cannot be read or understood.
    pub(crate) fn load(path: &Utf8Path, root: Utf8PathBuf) -> Result<Option<Self>, Error> {
        if !path.is_file() {
            return Ok(None);
        }

        let text = fs::read_to_string(path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.to_owned(),
            source,
        })?;

        Self::parse(&text, path, root).map(Some)
    }

    /// Adds one entry, keeping the lookup and the seen list in step with it.
    fn push(&mut self, entry: Entry) {
        // A file naming the same finding twice is a file somebody merged badly, and the second
        // entry says nothing the first did not.
        if self.index.contains_key(&entry) {
            return;
        }

        let _ignored = self.index.insert(entry.clone(), self.entries.len());
        self.entries.push(entry);
        self.seen.push(AtomicBool::new(false));
    }

    /// Whether a finding is new, recording it against the baseline if it is not.
    ///
    /// Takes `&self` rather than `&mut self` because the run consults one baseline while the
    /// findings it is filtering are borrowed from the batch being reported; recording the match
    /// through interior mutability is what keeps that from becoming a borrow the loop cannot give.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn admits(&self, path: &Utf8Path, source: &str, word: &str, offset: usize) -> bool {
        let entry = Entry::of(&self.root, path, source, word, offset);

        match self.index.get(&entry) {
            Some(&index) => {
                self.seen[index].store(true, Ordering::Relaxed);
                false
            }
            None => true,
        }
    }

    /// Retains only the findings the baseline admits, processing them as a batch.
    ///
    /// Hoists the path normalization out of the per-finding loop and pre-indexes word
    /// occurrences so that the total cost is `O(unique_words × source + findings)` instead of
    /// `O(findings × source)`.
    pub(crate) fn retain_admitted(&self, path: &Utf8Path, source: &str, findings: &mut Vec<Finding>) {
        if self.entries.is_empty() || findings.is_empty() {
            return;
        }

        let normalized = path::portable(&relative_to(&self.root, path));

        // Collect distinct words (owned) so each is scanned once in `source`.
        let words: HashSet<String> = findings.iter().map(|f| f.word().to_owned()).collect();
        let mut word_matches: HashMap<String, Vec<(usize, u32)>> = HashMap::with_capacity(words.len());
        for word in &words {
            let matches: Vec<(usize, u32)> = source
                .match_indices(word.as_str())
                .map(|(at, _)| (at, fingerprint(line_at(source, at))))
                .collect();
            let _ = word_matches.insert(word.clone(), matches);
        }

        findings.retain(|finding| {
            let word = finding.word();
            let offset = finding.span().start;
            let line_fp = fingerprint(line_at(source, offset));

            let occurrence = word_matches.get(word).map_or(0, |occurrences| {
                occurrences
                    .iter()
                    .take_while(|(at, _)| *at < offset)
                    .filter(|(_, fp)| *fp == line_fp)
                    .count()
                    .try_into()
                    .unwrap_or(u32::MAX)
            });

            let entry = Entry {
                path: normalized.clone(),
                word: word.to_owned(),
                fingerprint: line_fp,
                occurrence,
            };

            match self.index.get(&entry) {
                Some(&index) => {
                    self.seen[index].store(true, Ordering::Relaxed);
                    false
                }
                None => true,
            }
        });
    }

    /// The frozen findings this run did not produce, named as a person would look for them.
    ///
    /// These are the ones somebody has since fixed. Naming them is what stops a baseline from
    /// growing forever: a file that only ever gains lines stops describing the project.
    #[must_use]
    pub(crate) fn unmatched(&self) -> Vec<String> {
        self.entries
            .iter()
            .zip(&self.seen)
            .filter(|(_entry, seen)| !seen.load(Ordering::Relaxed))
            .map(|(entry, _seen)| format!("`{}` in {}", entry.word, entry.path))
            .collect()
    }

    /// How many findings are frozen.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is frozen.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
