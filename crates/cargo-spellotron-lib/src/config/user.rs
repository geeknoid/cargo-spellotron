//! The user's own configuration file and personal word list.

use super::file::FILE_NAME;
use super::{RawConfig, Source, raw};
use camino::Utf8PathBuf;

/// The user's own configuration file, which applies to every project they work on.
#[must_use]
pub fn user_file() -> Option<Utf8PathBuf> {
    let directory = dirs::config_dir()?;
    let path = Utf8PathBuf::from_path_buf(directory.join("spellotron").join(FILE_NAME)).ok()?;

    path.is_file().then_some(path)
}

/// The name of the user's personal word list, kept beside their configuration file.
pub const USER_WORDS: &str = "words.txt";

/// Where the user's personal word list lives, whether or not it exists yet.
///
/// A word list by convention rather than by configuration, because the alternative asks someone
/// who wants to accept one word to first learn the configuration format, create a file, and point
/// the second at the first. The editor's "always accept this word" action writes here, and every
/// run reads it if it is there.
#[must_use]
pub fn user_words_path() -> Option<Utf8PathBuf> {
    let directory = dirs::config_dir()?;

    Utf8PathBuf::from_path_buf(directory.join("spellotron").join(USER_WORDS)).ok()
}

/// The layer that the user's personal word list contributes, if they have one.
///
/// Expressed as an ordinary layer naming an ordinary word list, so that it accumulates with the
/// project's lists like any other, appears in `spellotron config explain` with the file it came
/// from, and is dropped by `--no-user-config` along with the rest of the user's opinions.
#[must_use]
pub fn user_words_layer() -> Option<(Source, RawConfig)> {
    let path = user_words_path().filter(|path| path.is_file())?;

    let raw = RawConfig {
        vocabulary: Some(raw::RawVocabulary {
            word_files: Some(vec![path.clone()]),
            ..raw::RawVocabulary::default()
        }),
        ..RawConfig::default()
    };

    Some((Source::User(path), raw))
}

#[cfg(test)]
mod tests {
    use crate::config::harness::{in_a_home_of_its_own, temp};
    use crate::config::user_words_path;
    use crate::config::{Source, layers_for};
    use std::fs;

    #[test]
    fn a_personal_word_list_is_a_layer_of_its_own() {
        // The list is a convention rather than a setting: it is contributed as an ordinary word
        // list so that it accumulates with the project's own and shows up in `config explain`.
        if in_a_home_of_its_own("config::user::tests::a_personal_word_list_is_a_layer_of_its_own") {
            return;
        }

        let (_guard, root) = temp();
        let words = user_words_path().expect("a configuration directory");
        fs::create_dir_all(words.parent().expect("a parent directory")).expect("created");
        fs::write(&words, "sesquipedalian\n").expect("written");

        let layers = layers_for(&root).expect("the personal list is read");

        assert_eq!(
            layers.entries().first().map(|(source, _)| source.clone()),
            Some(Source::User(words.clone()))
        );
        assert_eq!(layers.resolve(None).expect("resolves").config.word_files, [words]);
    }
}
