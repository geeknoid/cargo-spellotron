//! Checker construction: wires configuration into a [`WordChecker`](cargo_spellotron_engine::WordChecker).
//!
//! This module bridges the application's resolved configuration with the engine crate's checking
//! primitives, loading dictionaries, word lists, corpora, and policy into a ready-to-use checker.

use crate::IoOperation;
use crate::builtin;
use crate::config::Config;
use crate::{Error, dictionary};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Corpus, Dictionary, Inheritance, Tokenizer, WordChecker, WordList};
use std::borrow::Cow;
use std::fs;
use std::io;

type InputObserver<'a> = dyn FnMut(&Utf8Path, &[u8]) + 'a;

/// Builds the checker described by `config`.
///
/// Relative paths written in a configuration file have already been resolved against the file that
/// wrote them, by [`crate::config::Layers::resolve`]: a project's word list belongs to the project,
/// and should be found whichever directory the tool was run from. What reaches here still relative
/// therefore came from the command line, and `base` — the directory the run is rooted at — is what
/// those are resolved against, so that a path typed at a shell means what the shell means by it.
///
/// # Errors
///
/// Returns an error when a dictionary, word list, or corpus cannot be loaded or parsed.
pub fn build(config: &Config, base: &Utf8Path) -> Result<WordChecker, Error> {
    let sources = dictionary_sources(config, base)?;
    let mut dictionary = dictionary::load_all(&sources)?;
    let allowed = allowed(config, base, &mut dictionary)?;
    let policy = config.policy_with_allowed(allowed);
    let tokenizer = Tokenizer::new().with_split_identifiers(config.split_identifiers);

    Ok(WordChecker::new(dictionary, policy)
        .with_tokenizer(tokenizer)
        .with_corpus(corrections(config, base)?))
}

pub(crate) fn build_observed(config: &Config, base: &Utf8Path, observe: &mut InputObserver<'_>) -> Result<WordChecker, Error> {
    let sources = dictionary_sources(config, base)?;
    let mut dictionary = dictionary::load_all_observed(&sources, observe)?;
    let allowed = observed_allowed(config, base, &mut dictionary, observe)?;
    let policy = config.policy_with_allowed(allowed);
    let tokenizer = Tokenizer::new().with_split_identifiers(config.split_identifiers);

    Ok(WordChecker::new(dictionary, policy)
        .with_tokenizer(tokenizer)
        .with_corpus(observed_corrections(config, base, observe)?))
}

/// Every dictionary source to load, across every configured language, in a stable order.
///
/// A missing dictionary for any language is an error even when the others were found. The
/// alternative — carry on with what loaded — means a typo in one language name silently turns a
/// bilingual project into a monolingual one, and the only symptom is a page of misspellings in the
/// language that quietly went away. A non-English language with no bundled dictionary therefore
/// needs an explicit path or system discovery, and says so rather than passing empty-handed.
fn dictionary_sources(config: &Config, base: &Utf8Path) -> Result<Vec<dictionary::Source>, Error> {
    if config.languages.is_empty() {
        // `Config::languages` is never empty: the default is `["en_US"]`, and an empty list in a
        // configuration file is rejected when it is resolved.
        return Err(Error::Setting {
            key: String::from("dictionary.language"),
            detail: String::from("at least one language is required"),
        });
    }

    let explicit = resolved_paths(&config.search_paths, base);
    let mut sources = Vec::new();

    for language in &config.languages {
        let language_sources = dictionary::collect_sources(
            language,
            &explicit,
            config.use_builtin_english_dictionary,
            config.use_system_dictionaries,
        );

        if language_sources.is_empty() {
            return Err(Error::DictionaryNotFound {
                language: language.clone(),
                searched: dictionary::searched_directories(&explicit, config.use_system_dictionaries),
            });
        }

        sources.extend(language_sources);
    }

    Ok(sources)
}

fn observed_text(path: &Utf8Path, observe: &mut InputObserver<'_>) -> Result<String, Error> {
    let bytes = fs::read(path).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source,
    })?;
    observe(path, &bytes);
    String::from_utf8(bytes).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source: io::Error::new(io::ErrorKind::InvalidData, source),
    })
}

fn observed_allowed(
    config: &Config,
    base: &Utf8Path,
    dictionary: &mut Dictionary,
    observe: &mut InputObserver<'_>,
) -> Result<WordList, Error> {
    let mut list = WordList::new();

    for name in &config.domain_vocabularies {
        let words = builtin::list(name).ok_or_else(|| Error::Setting {
            key: String::from("vocabulary.domain-vocabularies"),
            detail: format!(
                "`{name}` is not a domain vocabulary; the available vocabularies are {}",
                builtin::names().join(", ")
            ),
        })?;
        extend_domain_vocabulary(&mut list, words)?;
    }

    for path in resolved_paths(&config.word_files, base) {
        let text = observed_text(&path, observe)?;
        add_word_file(&mut list, dictionary, &path, &text)?;
    }

    add_inline_words(&mut list, dictionary, &config.words)?;

    Ok(list)
}

fn observed_corrections(config: &Config, base: &Utf8Path, observe: &mut InputObserver<'_>) -> Result<Corpus, Error> {
    let mut corpus = Corpus::new();

    for source in builtin::english_correction_sources(config) {
        extend(&mut corpus, Utf8Path::new(BUNDLED_CORRECTIONS), source)?;
    }
    for path in resolved_paths(&config.correction_files, base) {
        let text = observed_text(&path, observe)?;
        extend(&mut corpus, &path, text)?;
    }
    extend_inline_corrections(config, &mut corpus)?;

    Ok(corpus)
}

/// The known misspellings this configuration consults.
///
/// The bundled corpus first and the project's own after it, because the later entry for a word
/// wins: a project that disagrees with a bundled correction says so by writing its own, which is
/// the only way to disagree with a file it cannot edit. The bundled corpus is English, so it is
/// consulted only when an English dictionary is configured, but a project's own correction files
/// are language-independent and are always loaded.
fn corrections(config: &Config, base: &Utf8Path) -> Result<Corpus, Error> {
    let mut corpus = Corpus::new();

    for source in builtin::english_correction_sources(config) {
        extend(&mut corpus, Utf8Path::new(BUNDLED_CORRECTIONS), source)?;
    }

    for path in resolved_paths(&config.correction_files, base) {
        let text = fs::read_to_string(&path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.clone(),
            source,
        })?;

        extend(&mut corpus, &path, text)?;
    }

    extend_inline_corrections(config, &mut corpus)?;

    Ok(corpus)
}

fn extend_inline_corrections(config: &Config, corpus: &mut Corpus) -> Result<(), Error> {
    if !config.corrections.is_empty() {
        for (word, corrections) in &config.corrections {
            if word.is_empty() || word.chars().any(char::is_whitespace) || word.contains(',') {
                return Err(inline_correction_error(word, "the typo must be one non-whitespace token"));
            }
            if corrections.is_empty() {
                return Err(inline_correction_error(word, "at least one correction is required"));
            }
            if corrections
                .iter()
                .any(|correction| correction.is_empty() || correction.chars().any(|character| matches!(character, ',' | '\n' | '\r')))
            {
                return Err(inline_correction_error(
                    word,
                    "each correction must be a non-empty value without commas or line breaks",
                ));
            }
        }

        let text = config
            .corrections
            .iter()
            .map(|(word, corrections)| format!("{word},{}", corrections.join(",")))
            .collect::<Vec<_>>()
            .join("\n");
        corpus.extend_from_text(text).map_err(|error| Error::Setting {
            key: String::from("vocabulary.corrections"),
            detail: error.to_string(),
        })?;
    }

    Ok(())
}

fn inline_correction_error(word: &str, detail: &str) -> Error {
    Error::Setting {
        key: String::from("vocabulary.corrections"),
        detail: format!("`{word}`: {detail}"),
    }
}

/// Adds the entries in `text` to `corpus`, blaming `path` for anything unusable.
fn extend(corpus: &mut Corpus, path: &Utf8Path, text: impl Into<Cow<'static, str>>) -> Result<(), Error> {
    let text = text.into();
    corpus
        .extend_from_text(text.clone())
        .map_err(|error| auxiliary_parse_error(path, &text, &error))
}

fn auxiliary_parse_error(path: &Utf8Path, text: &str, error: &cargo_spellotron_engine::WordError) -> Error {
    let line = error
        .entry()
        .and_then(|entry| text.lines().position(|line| line == entry))
        .map_or(String::new(), |line| format!("line {}: ", line + 1));
    let reason = error.reason().unwrap_or("the file is malformed");

    Error::Config {
        path: path.to_owned(),
        detail: format!("{line}{reason}"),
    }
}

/// What the bundled corpus is called when an entry in it has to be blamed for something.
///
/// It cannot be, since a test asserts the bundled corpus parses, but an error type that carries a
/// path needs one and a made-up file name would send a reader looking for a file.
const BUNDLED_CORRECTIONS: &str = "<bundled corrections>";

/// The words this configuration accepts regardless of what the dictionary says.
fn allowed(config: &Config, base: &Utf8Path, dictionary: &mut Dictionary) -> Result<WordList, Error> {
    let mut list = WordList::new();

    for name in &config.domain_vocabularies {
        let words = builtin::list(name).ok_or_else(|| Error::Setting {
            key: String::from("vocabulary.domain-vocabularies"),
            detail: format!(
                "`{name}` is not a domain vocabulary; the available vocabularies are {}",
                builtin::names().join(", ")
            ),
        })?;

        extend_domain_vocabulary(&mut list, words)?;
    }

    for path in resolved_paths(&config.word_files, base) {
        let text = fs::read_to_string(&path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.clone(),
            source,
        })?;

        add_word_file(&mut list, dictionary, &path, &text)?;
    }

    add_inline_words(&mut list, dictionary, &config.words)?;

    Ok(list)
}

/// A word-list entry that accepts a word by inheriting a model word's affixes.
///
/// Written `<word> > <model>`, or `<word> > <model>@<language>` when the model must be pinned to
/// one of several dictionaries that know it. A plain one-word entry has no `>` and is unchanged.
#[derive(Debug, PartialEq, Eq)]
struct ModelEntry<'a> {
    word: &'a str,
    model: &'a str,
    source: Option<&'a str>,
}

/// The model entry `line` holds, if it is one rather than a plain word.
fn model_entry(line: &str) -> Option<ModelEntry<'_>> {
    let (word, spec) = line.split_once('>')?;
    let (model, source) = match spec.split_once('@') {
        Some((model, source)) => (model.trim(), Some(source.trim())),
        None => (spec.trim(), None),
    };

    Some(ModelEntry {
        word: word.trim(),
        model,
        source,
    })
}

/// Adds `text`, a word file, to `list`, injecting any model entries into `dictionary`.
///
/// Plain entries keep the word list's own casing rules; model entries are handed to the dictionary
/// so their derived forms are exactly the ones its affix rules generate. Blank lines and `#`
/// comments are ignored, and an entry that cannot be honored names the file and line.
fn add_word_file(list: &mut WordList, dictionary: &mut Dictionary, path: &Utf8Path, text: &str) -> Result<(), Error> {
    for (number, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let blame = |detail: String| Error::Config {
            path: path.to_owned(),
            detail: format!("line {}: {detail}", number + 1),
        };

        if let Some(entry) = model_entry(line) {
            inherit_model(dictionary, &entry, &blame)?;
        } else {
            list.insert(line)
                .map_err(|error| blame(String::from(error.reason().unwrap_or("the entry is not a word"))))?;
        }
    }

    Ok(())
}

/// Adds the inline `vocabulary.words`, injecting model entries into `dictionary`.
fn add_inline_words(list: &mut WordList, dictionary: &mut Dictionary, words: &[String]) -> Result<(), Error> {
    for word in words {
        let blame = |detail: String| Error::Setting {
            key: String::from("vocabulary.words"),
            detail: format!("`{word}`: {detail}"),
        };

        if let Some(entry) = model_entry(word) {
            inherit_model(dictionary, &entry, &blame)?;
        } else {
            list.insert(word)
                .map_err(|error| blame(String::from(error.reason().unwrap_or("the entry is not a word"))))?;
        }
    }

    Ok(())
}

/// Accepts `entry.word` by inheriting `entry.model`'s affixes, blaming the source when it cannot.
fn inherit_model(dictionary: &mut Dictionary, entry: &ModelEntry<'_>, blame: &impl Fn(String) -> Error) -> Result<(), Error> {
    let one_token = |value: &str| !value.is_empty() && !value.chars().any(char::is_whitespace);

    if !one_token(entry.word) {
        return Err(blame(String::from("the accepted word must be one non-whitespace token")));
    }
    if !one_token(entry.model) {
        return Err(blame(String::from("a model word must be one non-whitespace token after `>`")));
    }
    if entry.source.is_some_and(str::is_empty) {
        return Err(blame(String::from("the language after `@` must name a configured dictionary")));
    }

    match dictionary.accept_inflections_of(entry.word, entry.model, entry.source)? {
        Inheritance::Accepted => Ok(()),
        Inheritance::UnknownModel => Err(blame(entry.source.map_or_else(
            || format!("no configured dictionary knows the model word `{}`", entry.model),
            |source| format!("the `{source}` dictionary does not know the model word `{}`", entry.model),
        ))),
        Inheritance::Ambiguous { sources } => Err(blame(format!(
            "the model word `{}` is known by more than one dictionary ({}); choose one with `{} > {}@<language>`",
            entry.model,
            sources.join(", "),
            entry.word,
            entry.model,
        ))),
    }
}

fn extend_domain_vocabulary(list: &mut WordList, words: &str) -> Result<(), Error> {
    list.extend_from_text(words).map_err(|error| Error::Setting {
        key: String::from("vocabulary.domain-vocabularies"),
        detail: error.to_string(),
    })
}

/// Resolves each path against `base`, leaving absolute paths alone.
///
/// Public to the crate because a command that explains a verdict has to look in exactly the files
/// the checker looked in, and resolving them a second time by hand is how the two come to disagree.
pub(crate) fn resolved_paths(paths: &[Utf8PathBuf], base: &Utf8Path) -> Vec<Utf8PathBuf> {
    paths
        .iter()
        .map(|path| if path.is_absolute() { path.clone() } else { base.join(path) })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{build, build_observed, extend_domain_vocabulary};
    use crate::Error;
    use crate::builtin;
    use crate::config::Config;
    use camino::Utf8PathBuf;
    use cargo_spellotron_engine::WordList;
    use std::collections::BTreeMap;
    use std::fs;
    use std::io;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";

    #[test]
    fn an_invalid_bundled_domain_vocabulary_is_a_setting_error() {
        let mut words = WordList::new();

        let error = extend_domain_vocabulary(&mut words, "not one word\n").expect_err("invalid vocabulary");

        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"));
    }
    const DIC: &str = "2\nthe\nword\n";

    /// A directory holding a minimal dictionary, so `build` can get past loading it and reach the
    /// settings this module tests.
    fn dictionary_root() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");

        fs::write(root.join("en_US.aff"), AFF).expect("affix file");
        fs::write(root.join("en_US.dic"), DIC).expect("dictionary file");

        (guard, root)
    }

    fn config_with_corrections(corrections: BTreeMap<String, Vec<String>>, root: &Utf8PathBuf) -> Config {
        Config {
            search_paths: vec![root.clone()],
            use_builtin_english_corrections: false,
            corrections,
            ..Config::default()
        }
    }

    #[test]
    fn an_inline_correction_whose_typo_is_not_one_token_is_rejected() {
        let (_guard, root) = dictionary_root();
        let config = config_with_corrections(BTreeMap::from([(String::from("a b"), vec![String::from("c")])]), &root);

        let error = build(&config, &root).expect_err("a typo with whitespace is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.corrections"),
            "{error}"
        );
        assert!(error.to_string().contains("one non-whitespace token"), "{error}");
    }

    #[test]
    fn an_inline_correction_naming_more_than_one_alternative_with_a_comma_is_rejected() {
        let (_guard, root) = dictionary_root();
        let config = config_with_corrections(BTreeMap::from([(String::from("recieve"), vec![String::from("re,ceive")])]), &root);

        let error = build(&config, &root).expect_err("a correction with a comma is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.corrections"),
            "{error}"
        );
        assert!(error.to_string().contains("without commas or line breaks"), "{error}");
    }

    #[test]
    fn an_inline_correction_that_is_only_whitespace_is_still_refused_by_the_corpus() {
        // Whitespace alone passes this module's own check — it is not empty and holds none of the
        // characters it forbids — so this exercises the corpus rejecting it once it trims the field
        // down to nothing, rather than this module catching it itself.
        let (_guard, root) = dictionary_root();
        let config = config_with_corrections(BTreeMap::from([(String::from("recieve"), vec![String::from(" ")])]), &root);

        let error = build(&config, &root).expect_err("a whitespace-only correction is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.corrections"),
            "{error}"
        );
    }

    #[test]
    fn an_inline_correction_naming_no_alternative_at_all_is_rejected() {
        let (_guard, root) = dictionary_root();
        let config = config_with_corrections(BTreeMap::from([(String::from("recieve"), Vec::new())]), &root);

        let error = build(&config, &root).expect_err("a typo with no correction is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.corrections"),
            "{error}"
        );
        assert!(error.to_string().contains("at least one correction is required"), "{error}");
    }

    #[test]
    fn a_configuration_naming_no_language_at_all_is_rejected() {
        let (_guard, root) = dictionary_root();

        let config = Config {
            languages: Vec::new(),
            ..Config::default()
        };

        let error = super::dictionary_sources(&config, &root).expect_err("no language cannot be resolved");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "dictionary.language"),
            "{error}"
        );
        assert!(error.to_string().contains("at least one language is required"), "{error}");
    }

    #[test]
    fn a_correction_file_whose_entries_do_not_survive_trimming_names_the_file() {
        let (_guard, root) = dictionary_root();
        fs::write(root.join("corrections.csv"), "recieve, \n").expect("correction file");

        let config = Config {
            search_paths: vec![root.clone()],
            use_builtin_english_corrections: false,
            correction_files: vec![Utf8PathBuf::from("corrections.csv")],
            ..Config::default()
        };

        let error = build(&config, &root).expect_err("a correction that trims to nothing is invalid");

        assert!(error.to_string().contains("corrections.csv"), "{error}");
    }

    #[test]
    fn an_unknown_domain_vocabulary_names_what_is_available_instead() {
        let (_guard, root) = dictionary_root();
        let config = Config {
            search_paths: vec![root.clone()],
            domain_vocabularies: vec![String::from("not-a-real-vocabulary")],
            ..Config::default()
        };

        let error = build(&config, &root).expect_err("an unknown domain vocabulary is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"),
            "{error}"
        );
        assert!(error.to_string().contains("not-a-real-vocabulary"), "{error}");
    }

    #[test]
    fn a_word_file_entry_with_internal_whitespace_names_the_file() {
        let (_guard, root) = dictionary_root();
        fs::write(root.join("project.words"), "not one word\n").expect("word file");

        let config = Config {
            search_paths: vec![root.clone()],
            word_files: vec![Utf8PathBuf::from("project.words")],
            ..Config::default()
        };

        let error = build(&config, &root).expect_err("an entry with whitespace is invalid");

        assert!(error.to_string().contains("project.words"), "{error}");
    }

    #[test]
    fn an_inline_word_with_internal_whitespace_is_rejected() {
        let (_guard, root) = dictionary_root();
        let config = Config {
            search_paths: vec![root.clone()],
            words: vec![String::from("not one word")],
            ..Config::default()
        };

        let error = build(&config, &root).expect_err("an inline word with whitespace is invalid");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "vocabulary.words"), "{error}");
    }

    #[test]
    fn observed_build_covers_every_external_input_class_once() {
        let (_guard, root) = dictionary_root();
        fs::write(root.join("other.aff"), AFF).expect("second affix");
        fs::write(root.join("other.dic"), "1\notherword\n").expect("second dictionary");
        fs::write(root.join("project.words"), "projectword\n").expect("word file");
        fs::write(root.join("corrections.csv"), "wrold,world\n").expect("correction file");
        let config = Config {
            languages: vec![String::from("en_US"), String::from("other")],
            search_paths: vec![root.clone()],
            use_builtin_english_dictionary: false,
            domain_vocabularies: vec![builtin::names()[0].to_owned()],
            word_files: vec![Utf8PathBuf::from("project.words")],
            words: vec![String::from("inlineword")],
            correction_files: vec![Utf8PathBuf::from("corrections.csv")],
            corrections: BTreeMap::from([(String::from("recieve"), vec![String::from("receive")])]),
            ..Config::default()
        };
        let mut observed = Vec::new();

        let checker = build_observed(&config, &root, &mut |path, bytes| {
            observed.push((path.to_owned(), bytes.len()));
        })
        .expect("observed checker");

        assert_eq!(observed.len(), 6, "two dictionaries, a word file, and a correction file");
        assert!(checker.accepts("otherword"));
        assert!(checker.accepts("projectword"));
        assert!(checker.accepts("inlineword"));
        assert!(!checker.check("wrold").is_empty());
        assert!(!checker.check("recieve").is_empty());
    }

    #[test]
    fn observed_build_preserves_input_error_seams() {
        fn observe_nothing(_path: &camino::Utf8Path, _bytes: &[u8]) {}

        let (_guard, root) = dictionary_root();
        let empty = Config {
            languages: Vec::new(),
            ..Config::default()
        };
        let error = build_observed(&empty, &root, &mut observe_nothing).expect_err("languages are required");
        assert!(matches!(error, Error::Setting { key, .. } if key == "dictionary.language"));

        fs::write(root.join("invalid.words"), [0xff]).expect("invalid UTF-8");
        let invalid = Config {
            search_paths: vec![root.clone()],
            word_files: vec![Utf8PathBuf::from("invalid.words")],
            ..Config::default()
        };
        let error = build_observed(&invalid, &root, &mut observe_nothing).expect_err("invalid UTF-8 is rejected");
        assert!(matches!(error, Error::Io { source, .. } if source.kind() == io::ErrorKind::InvalidData));

        fs::write(root.join("invalid.words"), "not one word\n").expect("malformed word file");
        let error = build_observed(&invalid, &root, &mut observe_nothing).expect_err("malformed word file");
        assert!(matches!(error, Error::Config { path, .. } if path.ends_with("invalid.words")));

        fs::write(root.join("invalid.corrections"), "wrold, \n").expect("malformed corrections");
        let invalid_corrections = Config {
            search_paths: vec![root.clone()],
            use_builtin_english_corrections: false,
            correction_files: vec![Utf8PathBuf::from("invalid.corrections")],
            ..Config::default()
        };
        let error = build_observed(&invalid_corrections, &root, &mut observe_nothing).expect_err("malformed correction file");
        assert!(matches!(error, Error::Config { path, .. } if path.ends_with("invalid.corrections")));

        let missing = Config {
            search_paths: vec![root.clone()],
            word_files: vec![Utf8PathBuf::from("missing.words")],
            ..Config::default()
        };
        let error = build_observed(&missing, &root, &mut observe_nothing).expect_err("missing word file");
        assert!(matches!(error, Error::Io { source, .. } if source.kind() == io::ErrorKind::NotFound));

        let unknown = Config {
            search_paths: vec![root.clone()],
            domain_vocabularies: vec![String::from("not-a-real-vocabulary")],
            ..Config::default()
        };
        let error = build_observed(&unknown, &root, &mut observe_nothing).expect_err("unknown vocabulary");
        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"));

        let invalid_word = Config {
            search_paths: vec![root.clone()],
            words: vec![String::from("not one word")],
            ..Config::default()
        };
        let error = build_observed(&invalid_word, &root, &mut observe_nothing).expect_err("invalid inline word");
        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.words"));
    }
}
