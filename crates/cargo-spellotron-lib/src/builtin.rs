//! The word lists that ship inside the binary.
//!
//! Every project's first hour with a spell checker is spent listing the same jargon: `impl`,
//! `stdout`, `kubectl`, `viewport`. It is the same list in every project, nobody enjoys writing it,
//! and a checker that makes people write it is a checker they turn off. These are that list,
//! already written, chosen a topic at a time rather than all at once so that a Rust project is not
//! also accepting every word a Kubernetes cluster needs.

use crate::config::Config;
use crate::corrections;
use std::borrow::Cow;

/// The corpus of known misspellings that ships inside the binary.
///
/// A word list says what a project accepts; this says what is always wrong and what it was meant
/// to be. It is vendored rather than depended on so that the dependency tree and the compile time
/// stay what this project chose them to be, and it is refreshed by
/// `spellotron/tools/refresh-corrections.sh`.
pub const CORRECTIONS: &str = include_str!("../corrections/typos.csv");

/// The correction corpora this configuration consults, in the order they are loaded.
///
/// Empty unless the run is configured with an English dictionary: the bundled corpus is English,
/// and loading it beside a run that has only German or French dictionaries would report an English
/// spelling as the certain correction for a word in another language. When an English locale is
/// configured, the locale-neutral corpus is followed by the region-specific corrections the
/// configured locales select, so a British run corrects to `colour` where an American run corrects
/// to `color`.
///
/// The engine that loads the corpus and the fingerprint that keys the cache on it both go through
/// this one function, so the two can never disagree about what a run actually consults.
#[must_use]
pub(crate) fn english_correction_sources(config: &Config) -> Vec<Cow<'static, str>> {
    if !config.use_builtin_english_corrections {
        return Vec::new();
    }

    let locales = corrections::english_locales(&config.languages);
    if locales.is_empty() {
        return Vec::new();
    }

    let mut sources = vec![Cow::Borrowed(CORRECTIONS)];
    if let Some(regional) = corrections::regional_corrections(&locales) {
        sources.push(Cow::Owned(regional));
    }

    sources
}

/// The domain vocabularies that ship inside the binary, by configuration name.
pub const LISTS: &[(&str, &str)] = &[
    ("code", include_str!("domain-vocabularies/code.txt")),
    ("csharp", include_str!("domain-vocabularies/csharp.txt")),
    ("go", include_str!("domain-vocabularies/go.txt")),
    ("javascript", include_str!("domain-vocabularies/javascript.txt")),
    ("ops", include_str!("domain-vocabularies/ops.txt")),
    ("python", include_str!("domain-vocabularies/python.txt")),
    ("rust", include_str!("domain-vocabularies/rust.txt")),
    ("typescript", include_str!("domain-vocabularies/typescript.txt")),
    ("web", include_str!("domain-vocabularies/web.txt")),
];

/// The contents of the domain vocabulary called `name`.
#[must_use]
pub fn list(name: &str) -> Option<&'static str> {
    LISTS
        .iter()
        .find(|&&(bundled, _words)| bundled == name)
        .map(|&(_bundled, words)| words)
}

/// The names of every domain vocabulary, for an error message that has to say what was available.
#[must_use]
pub fn names() -> Vec<&'static str> {
    LISTS.iter().map(|&(name, _words)| name).collect()
}
