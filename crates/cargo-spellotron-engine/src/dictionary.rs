use crate::WordError;
use alloc::sync::Arc;
use core::fmt::{self, Debug, Formatter};

/// One or more Hunspell-format dictionaries, consulted as though they were one.
///
/// The `.aff`/`.dic` pair is the format essentially every open dictionary is published in, for
/// essentially every language. Reading it directly is what lets this project ship a dictionary
/// story that does not begin with "first install a system package".
///
/// The implementation is [`spellbook`], a pure-Rust port of Nuspell. There is no C here, no
/// `build.rs`, and nothing to find on the host at build time.
///
/// # Several languages at once
///
/// A codebase whose comments are German and whose identifiers are English is not bilingual by
/// accident, and asking it to choose one dictionary means accepting a page of false positives
/// either way. [`Dictionary::and`] adds another language, and from then on:
///
/// * **A word any of them knows is spelled correctly.** Acceptance is a union, because a word
///   that is German is a word, whichever list it came from.
/// * **Suggestions are offered in the order the languages were configured**, each language's
///   suggestions kept together, duplicates dropped, up to the caller's limit. There is no
///   sensible way to rank a German suggestion against an English one — they answer different
///   questions — so the first configured language leads, and a project that wants its own
///   language's suggestions first says so by naming it first.
///
/// # Cloning
///
/// Cloning shares the parsed tables. `spellbook` does not expose a serialized parsed form, but it
/// does support immutable shared access; keeping those tables behind an [`Arc`] is therefore the
/// safe supported reuse boundary within one process.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::Dictionary;
///
/// let aff = "SET UTF-8\n";
/// let english = "2\nhello\nworld\n";
/// let german = "1\nwelt\n";
/// let dictionary = Dictionary::new(aff, english)?.and(aff, german)?;
///
/// assert_eq!(dictionary.languages(), 2);
/// assert!(dictionary.check("welt"));
///
/// let mut suggestions = Vec::new();
/// dictionary.suggest("wrold", 3, &mut suggestions);
/// assert!(suggestions.iter().any(|word| word == "world"));
/// # Ok::<(), cargo_spellotron_engine::WordError>(())
/// ```
#[derive(Clone)]
pub struct Dictionary {
    /// Never empty: [`Dictionary::new`] puts the first one here and [`Dictionary::and`] appends.
    #[expect(
        clippy::rc_buffer,
        reason = "`Dictionary::and` needs a growable copy-on-write collection behind the shared pointer"
    )]
    inner: Arc<Vec<Inner>>,
}

/// One loaded dictionary, kept with the `.dic` text it was parsed from and an optional label.
///
/// The `.dic` text is retained so that a caller can accept a new word by naming a model word in the
/// dictionary — [`Dictionary::accept_inflections_of`] resolves that model's affix flags from this
/// text, which `spellbook` 0.4.2 exposes no getter for. It is shared behind an [`Arc`] so cloning
/// stays cheap. The label names the source, so an ambiguous model can be pinned to one of them.
#[derive(Clone)]
struct Inner {
    dictionary: spellbook::Dictionary,
    dic: Arc<str>,
    label: Option<Arc<str>>,
}

/// What accepting a word by a model word came to.
///
/// Returned rather than folded into an error because an unknown or ambiguous model is a
/// configuration mistake the caller reports in its own terms, with the file and line to hand,
/// while a genuinely malformed entry is the error.
///
/// See [`Dictionary::accept_inflections_of`] for the method that produces these values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inheritance {
    /// The word was added, inheriting the model word's affix rules.
    Accepted,

    /// No loaded dictionary knows the model word.
    UnknownModel,

    /// More than one source knows the model word with different rules; one must be named.
    Ambiguous {
        /// The labels of the sources that know the model, for a message that says how to choose.
        sources: Vec<String>,
    },
}

impl Dictionary {
    /// Reads a dictionary from the contents of its `.aff` and `.dic` files.
    ///
    /// Contents rather than paths, because the caller is better placed to decide where a
    /// dictionary comes from: a file, the cache, the network, or a byte array baked into the
    /// binary. This crate does no I/O at all.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a construction and lookup example.
    pub fn new(aff: &str, dic: &str) -> Result<Self, WordError> {
        Self::labeled(aff, dic, None)
    }

    /// As [`Dictionary::new`], naming the source so an ambiguous model word can be pinned to it.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a construction example.
    pub fn new_labeled(aff: &str, dic: &str, label: &str) -> Result<Self, WordError> {
        Self::labeled(aff, dic, Some(label))
    }

    fn labeled(aff: &str, dic: &str, label: Option<&str>) -> Result<Self, WordError> {
        Ok(Self {
            inner: Arc::new(vec![inner(aff, dic, label)?]),
        })
    }

    /// Adds another language, consulted after the ones already added.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a multilingual example.
    pub fn and(self, aff: &str, dic: &str) -> Result<Self, WordError> {
        self.and_labeled_inner(aff, dic, None)
    }

    /// As [`Dictionary::and`], naming the source so an ambiguous model word can be pinned to it.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a multilingual example.
    pub fn and_labeled(self, aff: &str, dic: &str, label: &str) -> Result<Self, WordError> {
        self.and_labeled_inner(aff, dic, Some(label))
    }

    fn and_labeled_inner(mut self, aff: &str, dic: &str, label: Option<&str>) -> Result<Self, WordError> {
        Arc::make_mut(&mut self.inner).push(inner(aff, dic, label)?);

        Ok(self)
    }

    /// Accepts `word` as though it were `model` with its affixes, if a loaded dictionary knows the
    /// model.
    ///
    /// The derived forms are exactly the ones `model`'s own affix rules generate — a product name
    /// with a noun model gains its plural, a domain verb with a verb model gains its tenses — and
    /// nothing more, so accepting a word this way is narrower than accepting arbitrary prefixes and
    /// suffixes. When several sources know the model with different rules the result is
    /// [`Inheritance::Ambiguous`] rather than a silent choice; `source` pins the resolution to the
    /// dictionary with that label.
    ///
    /// # Errors
    ///
    /// Fails only if the model's flags cannot be applied to the word, which a model drawn from the
    /// same dictionary does not do; an unknown or ambiguous model is reported through the returned
    /// [`Inheritance`] instead.
    ///
    /// See [`Dictionary`] for construction examples and [`Inheritance`] for the three outcomes.
    pub fn accept_inflections_of(&mut self, word: &str, model: &str, source: Option<&str>) -> Result<Inheritance, WordError> {
        let mut matches: Vec<(usize, String, String)> = Vec::new();
        for (index, inner) in self.inner.iter().enumerate() {
            if let Some(requested) = source
                && inner.label.as_deref() != Some(requested)
            {
                continue;
            }

            if let Some(flags) = model_flags(&inner.dic, model) {
                let label = inner.label.as_deref().map_or_else(|| format!("source {}", index + 1), String::from);
                matches.push((index, flags, label));
            }
        }

        let Some((index, flags, _label)) = matches.first() else {
            return Ok(Inheritance::UnknownModel);
        };

        if matches.iter().any(|(_, other, _)| other != flags) {
            let mut sources: Vec<String> = matches.iter().map(|(_, _, label)| label.clone()).collect();
            sources.dedup();
            return Ok(Inheritance::Ambiguous { sources });
        }

        let entry = if flags.is_empty() {
            word.to_owned()
        } else {
            format!("{word}/{flags}")
        };
        Arc::make_mut(&mut self.inner)[*index]
            .dictionary
            .add(&entry)
            .map_err(|error| WordError::inheritance(word, model, &error.to_string()))?;

        Ok(Inheritance::Accepted)
    }

    /// How many languages are consulted. Always at least one.
    ///
    /// See [`Dictionary`] for a multilingual example.
    #[must_use]
    pub fn languages(&self) -> usize {
        self.inner.len()
    }

    /// Whether any of the dictionaries contains `word`.
    ///
    /// See [`Dictionary`] for a lookup example.
    #[must_use]
    pub fn check(&self, word: &str) -> bool {
        self.inner.iter().any(|inner| inner.dictionary.check(word))
    }

    /// Appends up to `limit` suggested corrections for `word`.
    ///
    /// Appends rather than returns, so that a caller checking a whole file reuses one buffer.
    /// Whatever `out` already held is still there afterwards, and at most `limit` entries are
    /// added to it.
    ///
    /// See [`Dictionary`] for a suggestion example.
    pub fn suggest(&self, word: &str, limit: usize, out: &mut Vec<String>) {
        if limit == 0 {
            return;
        }

        if self.inner.len() == 1 && out.is_empty() {
            self.inner[0].dictionary.suggest(word, out);
            retain_first_occurrences(out);
            out.truncate(limit);
            return;
        }

        // The underlying suggester clears its buffer, so use a separate one to preserve existing entries.
        let mut found = Vec::new();
        let mut added = 0;

        for inner in self.inner.iter() {
            found.clear();
            inner.dictionary.suggest(word, &mut found);

            #[expect(
                clippy::iter_with_drain,
                reason = "`found` is reused across the languages, so it must not be consumed"
            )]
            for suggestion in found.drain(..) {
                if added >= limit {
                    return;
                }

                // Deduplicate across languages.
                if !out.contains(&suggestion) {
                    out.push(suggestion);
                    added = added.saturating_add(1);
                }
            }
        }
    }
}

fn retain_first_occurrences(words: &mut Vec<String>) {
    let mut index = 0;

    while index < words.len() {
        if words[..index].contains(&words[index]) {
            drop(words.remove(index));
        } else {
            index += 1;
        }
    }
}

/// Parses one `.aff`/`.dic` pair, keeping the `.dic` text and label for model-word resolution.
fn inner(aff: &str, dic: &str, label: Option<&str>) -> Result<Inner, WordError> {
    Ok(Inner {
        dictionary: spellbook::Dictionary::new(aff, dic).map_err(WordError::dictionary)?,
        dic: Arc::from(dic),
        label: label.map(Arc::from),
    })
}

/// The affix-flag field of the model word in `dic`, or `None` if the word is not a stem there.
///
/// The field is copied verbatim so it is re-encoded by exactly the affix file it came from, flag
/// encoding and `AF` aliases and all: a stem written `foo/1` where `1` is an alias hands back `1`,
/// which the same dictionary resolves the same way. Morphological data after the flags is dropped,
/// and a stem with no flags yields an empty field.
fn model_flags(dic: &str, model: &str) -> Option<String> {
    for line in dic.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);

        let Some(delimiter) = line.find(['/', ' ', '\t']) else {
            if line == model {
                return Some(String::new());
            }
            continue;
        };

        let (stem, rest) = line.split_at(delimiter);
        if stem != model {
            continue;
        }

        return Some(
            rest.strip_prefix('/')
                .map_or_else(String::new, |flags| flags.split([' ', '\t']).next().unwrap_or(flags).to_owned()),
        );
    }

    None
}

impl Debug for Dictionary {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        // The underlying dictionaries are a few hundred thousand stems and their affix tables
        // each. Printing them would be useless in a log and ruinous in a panic message.
        f.debug_struct("Dictionary")
            .field("languages", &self.inner.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{Dictionary, model_flags, retain_first_occurrences};
    use alloc::sync::Arc;

    #[test]
    fn cloning_shares_the_parsed_tables() {
        let dictionary = Dictionary::new("SET UTF-8\n", "1\nword\n").expect("dictionary");
        let cloned = dictionary.clone();

        assert!(Arc::ptr_eq(&dictionary.inner, &cloned.inner));
        assert!(cloned.check("word"));
    }

    #[test]
    fn duplicate_suggestions_keep_their_first_occurrence() {
        let mut words = vec![
            String::from("world"),
            String::from("word"),
            String::from("world"),
            String::from("word"),
            String::from("would"),
        ];

        retain_first_occurrences(&mut words);

        assert_eq!(words, ["world", "word", "would"]);
    }

    #[test]
    fn model_flags_reads_the_affix_field_and_ignores_the_rest() {
        assert_eq!(model_flags("2\nwalk/G\nrun\n", "walk"), Some(String::from("G")));
        assert_eq!(model_flags("2\nwalk/G\nrun\n", "run"), Some(String::new()));
        assert_eq!(model_flags("1\nwalk/G po:verb\n", "walk"), Some(String::from("G")));
        assert_eq!(model_flags("1\nwalk/G\n", "missing"), None);
    }
}
