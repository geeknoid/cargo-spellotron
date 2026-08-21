#[cfg(test)]
use crate::config::Config;
use camino::Utf8Path;
use cargo_spellotron_engine::Language;
use globset::{Glob, GlobMatcher};
use std::collections::BTreeMap;

/// Compiled `files.syntax` rules.
#[derive(Debug, Default)]
pub(crate) struct Overrides {
    rules: Vec<(GlobMatcher, Language)>,
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl Overrides {
    /// Compiles `settings`, dropping the entries it cannot use.
    ///
    /// A malformed glob or a language the tool does not know is skipped rather than failing the
    /// run: the languages list grows between releases, and a configuration written against a newer
    /// one should still check the rest of the project. A rule that never fires is visible in
    /// `spellotron config explain`, which is where a mistyped name is meant to be noticed.
    #[must_use]
    pub fn new(settings: &BTreeMap<String, String>) -> Self {
        let mut rules = Vec::new();
        for (pattern, name) in settings {
            let Ok(glob) = Glob::new(pattern) else {
                continue;
            };
            let mut language = None;
            for &(candidate, _extensions) in Language::ALL {
                if candidate.name().eq_ignore_ascii_case(name) {
                    language = Some(candidate);
                    break;
                }
            }
            let Some(language) = language else {
                continue;
            };
            rules.push((glob.compile_matcher(), language));
        }
        Self { rules }
    }

    /// The language `path` is overridden to, if any. The first matching rule wins.
    #[must_use]
    pub(crate) fn of(&self, path: &Utf8Path) -> Option<Language> {
        for (matcher, language) in &self.rules {
            if matcher.is_match(path.as_std_path()) {
                return Some(*language);
            }
        }
        None
    }
}

/// The source syntax a file should be checked as, honoring `files.syntax`.
///
/// A project's `.inc` files may be C, its `.tpl` files HTML, and its `Jenkinsfile` Groovy; no
/// extension table can know that, and the alternative to letting the project say so is that those
/// files go unchecked. An override wins over the extension table so that a project can also
/// correct a mapping the table got wrong.
#[must_use]
#[cfg(test)]
pub(crate) fn language_for(config: &Config, path: &Utf8Path) -> Option<Language> {
    Overrides::new(&config.syntax)
        .of(path)
        .or_else(|| Language::from_path(path.as_std_path()))
}
