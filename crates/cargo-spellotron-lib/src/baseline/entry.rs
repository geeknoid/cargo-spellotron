use crate::path;
use crate::profile::relative_to;
use camino::Utf8Path;

/// One frozen finding.
#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Entry {
    /// The file, relative to the project root, written with forward slashes.
    pub(super) path: String,

    /// The word that was reported.
    pub(super) word: String,

    /// A fingerprint of the line it was on.
    pub(super) fingerprint: u32,

    /// Which occurrence of the same word on identical line text this is.
    pub(super) occurrence: u32,
}

impl Entry {
    /// The entry one finding would be frozen as.
    pub(super) fn of(root: &Utf8Path, path: &Utf8Path, source: &str, word: &str, offset: usize) -> Self {
        let line_fingerprint = fingerprint(line_at(source, offset));

        Self {
            path: normalize(&relative_to(root, path)),
            word: word.to_owned(),
            fingerprint: line_fingerprint,
            occurrence: occurrence(source, word, line_fingerprint, offset),
        }
    }

    /// Reads one line of a baseline file.
    ///
    /// Split from the right, because a path may contain a space and neither a word nor a
    /// fingerprint ever will.
    pub(super) fn parse(line: &str) -> Option<Self> {
        let (rest, last) = line.rsplit_once(char::is_whitespace)?;
        let (rest, fingerprint, occurrence) = if let Some(number) = last.strip_prefix('#') {
            let (rest, fingerprint) = rest.trim_end().rsplit_once(char::is_whitespace)?;

            (rest, fingerprint, number.parse().ok()?)
        } else {
            (rest, last, 0)
        };
        let (path, word) = rest.trim_end().rsplit_once(char::is_whitespace)?;

        let path = path.trim();
        let word = word.trim();

        // The word cannot be empty: the split found whitespace after `trim_end`, so there is at
        // least one character to its right. The path can, when the line begins with whitespace.
        if path.is_empty() {
            return None;
        }

        Some(Self {
            path: path.to_owned(),
            word: word.to_owned(),
            fingerprint: u32::from_str_radix(fingerprint.trim(), 16).ok()?,
            occurrence,
        })
    }
}

fn occurrence(source: &str, word: &str, line_fingerprint: u32, offset: usize) -> u32 {
    source
        .match_indices(word)
        .take_while(|(at, _word)| *at < offset)
        .filter(|(at, _word)| fingerprint(line_at(source, *at)) == line_fingerprint)
        .count()
        .try_into()
        .unwrap_or(u32::MAX)
}

/// A path as a baseline writes it: with forward slashes.
///
/// The file is committed and read on every platform the project is developed on, so a separator
/// that differed between them would make the baseline resurrect every finding for half the team.
fn normalize(path: &Utf8Path) -> String {
    path::portable(path)
}

/// The line of `source` that `offset` falls on, trimmed.
pub(super) fn line_at(source: &str, offset: usize) -> &str {
    let offset = offset.min(source.len());

    // Both ends are found at a line break, which is a character boundary, so neither of these can
    // split a character — and the `get` covers the case where `offset` landed inside one.
    let start = source
        .get(..offset)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |index| index + 1);
    let end = source
        .get(offset..)
        .and_then(|after| after.find('\n'))
        .map_or(source.len(), |index| offset + index);

    source.get(start..end).unwrap_or_default().trim()
}

/// A stable fingerprint of one line.
///
/// FNV-1a, written out rather than taken from a hasher, because this value is committed to other
/// people's repositories: it has to mean the same thing next year, on another platform, built with
/// another compiler. A `Hash` implementation guarantees none of that.
pub(super) fn fingerprint(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;

    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }

    hash
}
