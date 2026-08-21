use super::picker::Picker;
use crate::Error;
use crate::config::config::{Config, segment_kind};
use crate::config::raw::{RawConfig, RawOptions, RawVocabulary};
use crate::{IoOperation, corrections, views};
use camino::Utf8PathBuf;
use cargo_spellotron_engine::SegmentKind;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

/// The `[options]` table of a layer, if it has one.
const fn options(raw: &RawConfig) -> Option<&RawOptions> {
    raw.options.as_ref()
}

/// The `[vocabulary]` table of a layer, if it has one.
const fn vocabulary(raw: &RawConfig) -> Option<&RawVocabulary> {
    raw.vocabulary.as_ref()
}

/// Resolves the `[dictionary]` settings into `config`.
///
/// The three groups are separate functions because they are separate tables in the file and
/// because one function that resolved all nineteen settings would be past the length anyone reads
/// through.
///
/// # Errors
///
/// Fails if no language is left to check against.
pub(super) fn dictionary_settings(picker: &mut Picker<'_>, defaults: &Config, config: &mut Config) -> Result<(), Error> {
    config.languages = picker.pick("dictionary.language", defaults.languages.clone(), |raw| {
        let d = raw.dictionary.as_ref()?;
        Some(d.language.clone()?.into_vec())
    });

    config.search_paths = picker.accumulate_paths("dictionary.search-paths", |raw| {
        let d = raw.dictionary.as_ref()?;
        d.search_paths.clone()
    })?;

    config.use_builtin_english_dictionary = picker.pick(
        "dictionary.use-builtin-english-dictionary",
        defaults.use_builtin_english_dictionary,
        |raw| {
            let d = raw.dictionary.as_ref()?;
            d.use_builtin_english_dictionary
        },
    );

    config.use_system_dictionaries = picker.pick("dictionary.use-system-dictionaries", defaults.use_system_dictionaries, |raw| {
        let d = raw.dictionary.as_ref()?;
        d.use_system_dictionaries
    });

    // `language = []` is almost certainly a mistake — an empty list cannot check anything — and
    // diagnosing it here names the setting, where diagnosing it at load time would only be able to
    // say that no dictionary was found.
    if config.languages.is_empty() {
        return Err(Error::Setting {
            key: String::from("dictionary.language"),
            detail: String::from("at least one language is required"),
        });
    }

    Ok(())
}

/// Loads policy replacements in file order, with later entries winning.
fn load_replacement_files(paths: &[Utf8PathBuf]) -> Result<BTreeMap<String, String>, Error> {
    let mut replacements = BTreeMap::new();

    for path in paths {
        let text = fs::read_to_string(path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.clone(),
            source,
        })?;

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let invalid = |detail: &str| Error::Config {
                path: path.clone(),
                detail: format!("line {}: {detail}", number + 1),
            };
            let Some((word, replacement)) = line.split_once(',') else {
                return Err(invalid("expected `word,replacement`"));
            };
            let word = word.trim();
            let replacement = replacement.trim();

            if word.is_empty() || word.chars().any(char::is_whitespace) {
                return Err(invalid("the word must be one non-whitespace token"));
            }
            if replacement.is_empty() {
                return Err(invalid("the replacement must not be empty"));
            }
            if replacement.contains(',') {
                return Err(invalid("a policy replacement must name exactly one replacement"));
            }

            let _previous = replacements.insert(word.to_owned(), replacement.to_owned());
        }
    }

    Ok(replacements)
}

/// Loads forbidden terms in file order, one non-comment line each.
///
/// A `BTreeSet` because a forbidden term carries no replacement and a repeat is simply the same
/// term; the casing rule is applied when a word is matched, not here, so terms are stored exactly
/// as written.
fn load_forbidden_files(paths: &[Utf8PathBuf]) -> Result<BTreeSet<String>, Error> {
    let mut forbidden = BTreeSet::new();

    for path in paths {
        let text = fs::read_to_string(path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.clone(),
            source,
        })?;

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if line.chars().any(char::is_whitespace) {
                return Err(Error::Config {
                    path: path.clone(),
                    detail: format!("line {}: a forbidden term must be one non-whitespace token", number + 1),
                });
            }

            let _inserted = forbidden.insert(line.to_owned());
        }
    }

    Ok(forbidden)
}

/// Resolves the `[files]` settings into `config`.
pub(super) fn file_settings(picker: &mut Picker<'_>, defaults: &Config, config: &mut Config) {
    config.include = picker.pick("files.include", defaults.include.clone(), |raw| {
        let f = raw.files.as_ref()?;
        f.include.clone()
    });

    config.exclude = picker.pick("files.exclude", defaults.exclude.clone(), |raw| {
        let f = raw.files.as_ref()?;
        f.exclude.clone()
    });

    config.respect_gitignore = picker.pick("files.respect-gitignore", defaults.respect_gitignore, |raw| {
        let f = raw.files.as_ref()?;
        f.respect_gitignore
    });

    config.visit_hidden = picker.pick("files.visit-hidden", defaults.visit_hidden, |raw| {
        let f = raw.files.as_ref()?;
        f.visit_hidden
    });

    config.syntax = picker.accumulate_map("files.syntax", |raw| {
        let f = raw.files.as_ref()?;
        f.syntax.clone()
    });
}

/// Resolves the `[options]` settings into `config`.
///
/// # Errors
///
/// Fails if `scope` names a kind of text that does not exist.
pub(super) fn option_settings(picker: &mut Picker<'_>, defaults: &Config, config: &mut Config) -> Result<(), Error> {
    let segment_names = picker.pick(
        "options.scope",
        defaults.segments.iter().map(|kind| String::from(kind.name())).collect(),
        |raw| {
            let options = options(raw)?;
            options.scope.clone()
        },
    );

    config.segments = segment_names
        .iter()
        .map(|name| segment_kind(name))
        .collect::<Result<Vec<SegmentKind>, Error>>()?;

    config.min_length = picker.pick("options.min-length", defaults.min_length, |raw| {
        let options = options(raw)?;
        options.min_length
    });

    config.skip_acronyms = picker.pick("options.skip-acronyms", defaults.skip_acronyms, |raw| {
        let options = options(raw)?;
        options.skip_acronyms
    });

    config.skip_words_with_digits = picker.pick("options.skip-words-with-digits", defaults.skip_words_with_digits, |raw| {
        let options = options(raw)?;
        options.skip_words_with_digits
    });

    config.split_identifiers = picker.pick("options.split-identifiers", defaults.split_identifiers, |raw| {
        let options = options(raw)?;
        options.split_identifiers
    });

    config.max_suggestions = picker.pick("options.max-suggestions", defaults.max_suggestions, |raw| {
        let options = options(raw)?;
        options.max_suggestions
    });

    config.skip_patterns = picker.accumulate("options.skip-patterns", |raw| {
        let options = options(raw)?;
        options.skip_patterns.clone()
    });

    config.markdown_links = picker.pick("options.markdown-links", defaults.markdown_links, |raw| {
        let options = options(raw)?;
        options.markdown_links
    });

    config.report_english_variants = picker.pick("options.report-english-variants", defaults.report_english_variants, |raw| {
        let options = options(raw)?;
        options.report_english_variants
    });

    if config.report_english_variants && !config.languages.iter().any(|language| corrections::is_english(language)) {
        return Err(Error::Setting {
            key: String::from("options.report-english-variants"),
            detail: String::from(
                "English variant reporting requires at least one English dictionary, \
                 but no configured language is English",
            ),
        });
    }

    // The default is the first configured dictionary's answer: English recognizes the editorial
    // `[sic]`, and other languages do not, because it is an English convention. The languages are
    // resolved before this table, so the choice is made here rather than in `Config::default`,
    // which does not know them.
    let sic_default = config.languages.first().is_some_and(|language| corrections::is_english(language));
    config.sic_suppression = picker.pick("options.sic-suppression", sic_default, |raw| {
        let options = options(raw)?;
        options.sic_suppression
    });

    Ok(())
}

/// Resolves the `[[views]]` blocks into `config`, compiling each one.
///
/// Views accumulate across layers like `[[overrides]]`, and their compiled form is stored so that
/// per-file resolution never has to parse a selector again. A malformed view — an unknown format
/// or kind, a bad glob, a selector that does not compile — is an [`Error::Setting`] here, at load,
/// so a mistake in a view is reported before any file is checked rather than silently doing nothing.
///
/// # Errors
///
/// Fails when any view does not compile.
pub(super) fn view_settings(picker: &mut Picker<'_>, config: &mut Config) -> Result<(), Error> {
    let (raw_views, source) = picker.gather(|raw| (!raw.views.is_empty()).then(|| raw.views.clone()));

    let rules = raw_views.iter().map(views::ViewRule::compile).collect::<Result<Vec<_>, Error>>()?;

    picker.note("views", views::render(&rules), source);
    config.views = rules;

    Ok(())
}

/// Resolves the `[vocabulary]` settings into `config`.
pub(super) fn vocabulary_settings(picker: &mut Picker<'_>, defaults: &Config, config: &mut Config) -> Result<(), Error> {
    config.correction_files = picker.accumulate_paths("vocabulary.correction-files", |raw| {
        let vocabulary = vocabulary(raw)?;
        vocabulary.correction_files.clone()
    })?;

    config.corrections = picker.accumulate_map("vocabulary.corrections", |raw| {
        let vocabulary = vocabulary(raw)?;
        Some(
            vocabulary
                .corrections
                .clone()?
                .into_iter()
                .map(|(word, corrections)| (word, corrections.into_vec()))
                .collect(),
        )
    });

    config.domain_vocabularies = picker.accumulate("vocabulary.domain-vocabularies", |raw| {
        let vocabulary = vocabulary(raw)?;
        vocabulary.domain_vocabularies.clone()
    });

    config.replacement_files = picker.accumulate_paths("vocabulary.replacement-files", |raw| {
        let vocabulary = vocabulary(raw)?;
        vocabulary.replacement_files.clone()
    })?;

    let replacements = picker.accumulate_map("vocabulary.replacements", |raw| {
        let vocabulary = vocabulary(raw)?;
        vocabulary.replacements.clone()
    });
    validate_replacements(&replacements)?;
    config.replacements = load_replacement_files(&config.replacement_files)?;
    config.replacements.extend(replacements);

    config.forbidden_files = picker.accumulate_paths("vocabulary.forbidden-files", |raw| {
        let vocabulary = vocabulary(raw)?;
        vocabulary.forbidden_files.clone()
    })?;

    let forbidden = picker.accumulate("vocabulary.forbidden", |raw| {
        let vocabulary = vocabulary(raw)?;
        vocabulary.forbidden.clone()
    });
    validate_forbidden(&forbidden, "vocabulary.forbidden")?;
    config.forbidden = load_forbidden_files(&config.forbidden_files)?;
    config.forbidden.extend(forbidden);

    config.use_builtin_english_corrections = picker.pick(
        "vocabulary.use-builtin-english-corrections",
        defaults.use_builtin_english_corrections,
        |raw| {
            let vocabulary = vocabulary(raw)?;
            vocabulary.use_builtin_english_corrections
        },
    );

    config.word_files = picker.accumulate_paths("vocabulary.word-files", |raw| {
        let vocabulary = vocabulary(raw)?;
        vocabulary.word_files.clone()
    })?;

    config.words = picker.accumulate("vocabulary.words", |raw| {
        let vocabulary = vocabulary(raw)?;
        vocabulary.words.clone()
    });

    Ok(())
}

fn validate_replacements(replacements: &BTreeMap<String, String>) -> Result<(), Error> {
    for (word, replacement) in replacements {
        let detail = if word.is_empty() || word.chars().any(char::is_whitespace) {
            Some("the word must be one non-whitespace token")
        } else if replacement.is_empty() {
            Some("the replacement must not be empty")
        } else if replacement.contains(',') {
            Some("a policy replacement must name exactly one replacement")
        } else if replacement.chars().any(|character| matches!(character, '\n' | '\r')) {
            Some("the replacement must not contain a line break")
        } else {
            None
        };

        if let Some(detail) = detail {
            return Err(Error::Setting {
                key: String::from("vocabulary.replacements"),
                detail: format!("`{word}`: {detail}"),
            });
        }
    }

    Ok(())
}

/// Rejects a forbidden term that is not a single non-whitespace token.
///
/// A forbidden term names one word, matched with the same casing rule as a replacement: a
/// whitespace-bearing or empty entry could never match a token and is almost certainly a mistake.
fn validate_forbidden(forbidden: &[String], key: &str) -> Result<(), Error> {
    for word in forbidden {
        if word.is_empty() || word.chars().any(char::is_whitespace) {
            return Err(Error::Setting {
                key: String::from(key),
                detail: format!("`{word}`: the term must be one non-whitespace token"),
            });
        }
    }

    Ok(())
}
