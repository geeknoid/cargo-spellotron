use super::Overrides;
use crate::Error;
use crate::config::Config;
use camino::Utf8Path;
use cargo_spellotron_engine::Language;
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::sync::Arc;

/// Which files a run should check.
///
/// Built once from the configuration so that the globs are compiled a single time rather than per
/// candidate, and so that an unusable glob is reported before the walk starts rather than partway
/// through a directory tree.
#[derive(Debug)]
pub(crate) struct Filter {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
    syntax: Arc<Overrides>,
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl Filter {
    /// Compiles the include and exclude globs of `config`.
    ///
    /// # Errors
    ///
    /// Returns an error when an include or exclude glob pattern is syntactically invalid.
    pub fn new(config: &Config) -> Result<Self, Error> {
        Ok(Self {
            include: compile("files.include", &config.include)?,
            exclude: compile("files.exclude", &config.exclude)?,
            syntax: Arc::new(Overrides::new(&config.syntax)),
        })
    }

    /// Whether `path`, expressed relative to the project root, should be checked.
    ///
    /// The base is the project root rather than the directory the walk started in, so that
    /// `files.include`, `files.exclude`, and an `[[overrides]]` block's `paths` all mean the same
    /// thing by the same pattern. A glob written in a configuration file is a statement about the
    /// project, and matching it against an absolute path would mean `target/**` never matched
    /// anything and the setting sat in the file doing nothing.
    ///
    /// A file is checked when a syntax rule or its extension names a source syntax the tool
    /// understands, it matches the include globs if any were given, and it matches none of the
    /// exclude globs. Excludes are
    /// applied last so that a broad include can be narrowed, which is the order people expect and
    /// the order that lets both settings be written independently.
    #[must_use]
    pub(crate) fn admits(&self, path: &Utf8Path) -> bool {
        if self.syntax.of(path).is_none() && Language::from_path(path.as_std_path()).is_none() {
            return false;
        }

        if self.include.as_ref().is_some_and(|include| !include.is_match(path.as_std_path())) {
            return false;
        }

        !self.exclude.as_ref().is_some_and(|exclude| exclude.is_match(path.as_std_path()))
    }
}

/// Compiles a list of globs, naming the setting they came from if one is malformed.
#[cfg_attr(coverage_nightly, coverage(off))]
fn compile(key: &str, patterns: &[String]) -> Result<Option<GlobSet>, Error> {
    if patterns.is_empty() {
        return Ok(None);
    }

    let mut builder = GlobSetBuilder::new();

    for pattern in patterns {
        let glob = match Glob::new(pattern) {
            Ok(glob) => glob,
            Err(error) => {
                return Err(Error::Setting {
                    key: key.to_owned(),
                    detail: format!("`{pattern}` is not a valid glob: {error}"),
                });
            }
        };

        _ = builder.add(glob);
    }

    let set = build_glob_set(&builder, key)?;

    Ok(Some(set))
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn build_glob_set(builder: &GlobSetBuilder, key: &str) -> Result<GlobSet, Error> {
    builder.build().map_err(|error| Error::Setting {
        key: key.to_owned(),
        detail: error.to_string(),
    })
}
