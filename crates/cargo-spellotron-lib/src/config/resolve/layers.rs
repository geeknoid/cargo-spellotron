use super::picker::Picker;
use super::resolved::Resolved;
use super::tables::{dictionary_settings, file_settings, option_settings, view_settings, vocabulary_settings};
use crate::Error;
use crate::config::config::Config;
use crate::config::raw::RawConfig;
use crate::config::source::Source;
use crate::patterns;
use crate::project_root::ProjectRoot;
use camino::{Utf8Path, Utf8PathBuf};
use globset::{Glob, GlobSet, GlobSetBuilder};

/// The configuration layers, in increasing order of precedence.
///
/// Layering is the part of a configuration system that people get wrong, and they get it wrong in
/// a specific way: the rules end up being per-setting, discovered by experiment. Here there is one
/// rule — a later layer that mentions a setting replaces an earlier one that did — with a single
/// deliberate exception for settings that accumulate, which is documented on
/// [`Layers::resolve`] and reported by `config explain` like everything else.
#[derive(Debug, Clone, Default)]
pub struct Layers {
    entries: Vec<(Source, RawConfig)>,
}

/// Override selectors and immutable layer fragments prepared once for fast per-path resolution.
#[derive(Debug)]
pub(crate) struct ResolutionPlan {
    base: Vec<EffectiveLayer>,
    overrides: Vec<OverridePlan>,
    command_line: Vec<EffectiveLayer>,
    root: ProjectRoot,
}

#[derive(Debug, Clone)]
pub(super) struct EffectiveLayer {
    pub(super) source: Source,
    pub(super) raw: RawConfig,
    pub(super) project_confined: bool,
}

/// One override block with its selector already compiled.
#[derive(Debug)]
struct OverridePlan {
    selector: Result<GlobSet, String>,
    layer: EffectiveLayer,
}

/// The ordered override blocks matching one path.
pub(crate) type OverrideKey = Vec<usize>;

impl Layers {
    /// Creates an empty stack, which resolves to the built-in defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a layer above every layer already added.
    pub fn push(&mut self, source: Source, raw: RawConfig) {
        self.entries.push((source, raw));
    }

    /// The layers, lowest first.
    #[must_use]
    pub(crate) fn entries(&self) -> &[(Source, RawConfig)] {
        &self.entries
    }

    /// The first writable word list owned by the project or one of its manifests.
    pub(crate) fn project_word_file(&self, root: &ProjectRoot) -> Result<Option<Utf8PathBuf>, Error> {
        self.entries
            .iter()
            .rev()
            .find_map(|(source, raw)| {
                if !matches!(source, Source::Project(_) | Source::Manifest(_)) {
                    return None;
                }

                let path = raw.vocabulary.as_ref()?.word_files.as_ref()?.iter().next()?;
                let base = source.directory()?;

                Some(root.resolve("vocabulary.word-files", path, &base))
            })
            .transpose()
    }

    /// The first correction file owned by the project or one of its manifests.
    ///
    /// The counterpart to [`Layers::project_word_file`] for known misspellings: a correction
    /// remembered during interactive fixing is written here, and never to a user or otherwise
    /// unread layer, so the run that reads the configuration is the run that reads what it wrote.
    pub(crate) fn project_correction_file(&self, root: &ProjectRoot) -> Result<Option<Utf8PathBuf>, Error> {
        self.entries
            .iter()
            .rev()
            .find_map(|(source, raw)| {
                if !matches!(source, Source::Project(_) | Source::Manifest(_)) {
                    return None;
                }

                let path = raw.vocabulary.as_ref()?.correction_files.as_ref()?.iter().next()?;
                let base = source.directory()?;

                Some(root.resolve("vocabulary.correction-files", path, &base))
            })
            .transpose()
    }

    /// The active dedicated project configuration file, if this run loaded one.
    pub(crate) fn project_config_file(&self) -> Option<Utf8PathBuf> {
        self.entries.iter().rev().find_map(|(source, _)| match source {
            Source::Project(path) => Some(path.clone()),
            _ => None,
        })
    }

    /// Validates settings whose compiled form must never fail during a file check.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        for (_source, raw) in &self.entries {
            Self::validate_raw(raw)?;

            for over in &raw.overrides {
                if let Some(options) = &over.options
                    && let Some(patterns) = &options.skip_patterns
                {
                    let _ = patterns::Ignores::compile(patterns)?;
                }
            }
        }

        Ok(())
    }

    /// Resolves the settings that apply to `path`, or the settings that apply generally when
    /// `path` is `None`.
    ///
    /// Most settings take the value from the highest layer that mentions them. Settings resolved
    /// with `accumulate`, `accumulate_map`, or `accumulate_paths` combine every layer instead,
    /// because replacing additions such as a user's words with a project's additions would silently
    /// discard both useful configuration and its provenance.
    ///
    /// # Errors
    ///
    /// Returns an error when a resolved path cannot be read or a setting value is invalid.
    pub fn resolve(&self, path: Option<&Utf8Path>) -> Result<Resolved, Error> {
        let effective = self.effective_layers(path)?;
        Self::resolve_effective(&effective, true, None)
    }

    pub(crate) fn resolve_in(&self, root: &ProjectRoot, path: Option<&Utf8Path>) -> Result<Resolved, Error> {
        let effective = self.effective_layers(path)?;
        Self::resolve_effective(&effective, true, Some(root))
    }

    /// Resolves a prepared effective layer set without building provenance strings.
    fn resolve_effective(effective: &[EffectiveLayer], explain: bool, root: Option<&ProjectRoot>) -> Result<Resolved, Error> {
        let defaults = Config::default();
        let mut picker = Picker::new(effective, explain, root);

        let mut config = Config::default();

        dictionary_settings(&mut picker, &defaults, &mut config)?;
        vocabulary_settings(&mut picker, &defaults, &mut config)?;
        file_settings(&mut picker, &defaults, &mut config);
        option_settings(&mut picker, &defaults, &mut config)?;
        view_settings(&mut picker, &mut config)?;

        Ok(Resolved {
            config,
            explanations: picker.finish(),
        })
    }

    fn validate_raw(raw: &RawConfig) -> Result<(), Error> {
        if let Some(options) = &raw.options
            && let Some(patterns) = &options.skip_patterns
        {
            let _ = patterns::Ignores::compile(patterns)?;
        }

        Ok(())
    }

    /// The layers that apply to `path`, with every matching override in one precedence tier.
    fn effective_layers(&self, path: Option<&Utf8Path>) -> Result<Vec<EffectiveLayer>, Error> {
        let mut effective = Vec::with_capacity(self.entries.len());
        let mut overrides = Vec::new();
        let mut command_line = Vec::new();

        for (source, raw) in &self.entries {
            let layer = EffectiveLayer {
                source: source.clone(),
                raw: raw.clone(),
                project_confined: project_confined(source),
            };
            if matches!(source, Source::CommandLine) {
                command_line.push(layer);
            } else {
                effective.push(layer);
            }

            for over in &raw.overrides {
                let Some(path) = path else {
                    continue;
                };

                if !matches_any(&over.paths, path)? {
                    continue;
                }

                overrides.push(EffectiveLayer {
                    source: Source::Override {
                        file: file_of(source),
                        selector: over.paths.join(", "),
                    },
                    raw: RawConfig {
                        dictionary: over.dictionary.clone(),
                        options: over.options.clone(),
                        vocabulary: over.vocabulary.clone(),
                        views: over.views.clone().unwrap_or_default(),
                        ..RawConfig::default()
                    },
                    project_confined: project_confined(source),
                });
            }
        }

        effective.extend(overrides);
        effective.extend(command_line);

        Ok(effective)
    }
}

impl ResolutionPlan {
    /// Compiles every override selector and freezes the precedence plan.
    pub(crate) fn new(layers: &Layers, root: ProjectRoot) -> Result<Self, Error> {
        layers.validate()?;

        let mut base = Vec::with_capacity(layers.entries.len());
        let mut overrides = Vec::new();
        let mut command_line = Vec::new();

        for (source, raw) in &layers.entries {
            let layer = EffectiveLayer {
                source: source.clone(),
                raw: raw.clone(),
                project_confined: project_confined(source),
            };
            if matches!(source, Source::CommandLine) {
                command_line.push(layer);
            } else {
                base.push(layer);
            }

            for over in &raw.overrides {
                overrides.push(OverridePlan {
                    selector: compile_selector_detail(&over.paths),
                    layer: EffectiveLayer {
                        source: Source::Override {
                            file: file_of(source),
                            selector: over.paths.join(", "),
                        },
                        raw: RawConfig {
                            dictionary: over.dictionary.clone(),
                            options: over.options.clone(),
                            vocabulary: over.vocabulary.clone(),
                            views: over.views.clone().unwrap_or_default(),
                            ..RawConfig::default()
                        },
                        project_confined: project_confined(source),
                    },
                });
            }
        }

        Ok(Self {
            base,
            overrides,
            command_line,
            root,
        })
    }

    /// The override set selecting `path`, in precedence order.
    pub(crate) fn matching(&self, path: &Utf8Path) -> Result<OverrideKey, Error> {
        self.overrides
            .iter()
            .enumerate()
            .filter_map(|(index, over)| match &over.selector {
                Ok(selector) => selector.is_match(path.as_std_path()).then_some(Ok(index)),
                Err(detail) => Some(Err(Error::Setting {
                    key: String::from("overrides.paths"),
                    detail: detail.clone(),
                })),
            })
            .collect()
    }

    /// Resolves one matched override set without rendering provenance.
    pub(crate) fn resolve(&self, key: &[usize]) -> Result<Config, Error> {
        let mut effective = Vec::with_capacity(self.base.len() + key.len() + self.command_line.len());
        effective.extend(self.base.iter().cloned());
        effective.extend(
            key.iter()
                .filter_map(|&index| self.overrides.get(index).map(|over| over.layer.clone())),
        );
        effective.extend(self.command_line.iter().cloned());

        Ok(Layers::resolve_effective(&effective, false, Some(&self.root))?.config)
    }
}

/// The file a source came from, for naming an override in a message.
fn file_of(source: &Source) -> Utf8PathBuf {
    match *source {
        Source::User(ref path) | Source::Manifest(ref path) | Source::Project(ref path) => path.clone(),
        Source::Override { ref file, .. } => file.clone(),
        Source::Default | Source::CommandLine => Utf8PathBuf::new(),
    }
}

const fn project_confined(source: &Source) -> bool {
    matches!(source, Source::Manifest(_) | Source::Project(_) | Source::Override { .. })
}

/// Whether `path` matches any of `patterns`.
fn matches_any(patterns: &[String], path: &Utf8Path) -> Result<bool, Error> {
    Ok(compile_selector(patterns)?.is_match(path.as_std_path()))
}

/// Compiles one override selector, naming the setting and offending glob on failure.
fn compile_selector(patterns: &[String]) -> Result<GlobSet, Error> {
    compile_selector_detail(patterns).map_err(|detail| Error::Setting {
        key: String::from("overrides.paths"),
        detail,
    })
}

fn compile_selector_detail(patterns: &[String]) -> Result<GlobSet, String> {
    let mut builder = GlobSetBuilder::new();

    for pattern in patterns {
        let glob = Glob::new(pattern).map_err(|error| format!("`{pattern}` is not a valid glob: {error}"))?;

        let _ = builder.add(glob);
    }

    builder.build().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::super::picker::Explain as _;
    use super::{Layers, ResolutionPlan};
    use crate::Error;
    use crate::config::parse;
    use crate::config::raw::{RawConfig, RawOptions, RawOverride, RawVocabulary};
    use crate::config::source::Source;
    use crate::project_root::ProjectRoot;
    use camino::{Utf8Path, Utf8PathBuf};
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::TempDir;

    /// A layer with one override block, selecting `paths` and setting `options.min-length`.
    fn with_override(paths: &[&str]) -> RawConfig {
        RawConfig {
            overrides: vec![RawOverride {
                paths: paths.iter().map(|pattern| (*pattern).to_owned()).collect(),
                options: Some(RawOptions {
                    min_length: Some(9),
                    ..RawOptions::default()
                }),
                dictionary: None,
                vocabulary: None,
                views: None,
            }],
            ..RawConfig::default()
        }
    }

    /// The source that decided `key` when checking `path`.
    fn decided_by(layers: &Layers, path: &str, key: &str) -> Source {
        let resolved = layers.resolve(Some(Utf8Path::new(path))).expect("the settings resolve");

        resolved
            .explanations
            .iter()
            .find(|explanation| explanation.key == key)
            .expect("every setting is explained")
            .source
            .clone()
    }

    #[test]
    fn forbidden_terms_and_files_accumulate_across_layers() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("terms.txt"), "# ours\nmaster\nSLAVE\n").expect("forbidden file");

        let mut layers = Layers::new();
        layers.push(
            Source::User(root.join("user.toml")),
            parse(Utf8Path::new("spellotron.toml"), "[vocabulary]\nforbidden = [\"blacklist\"]\n").expect("parses"),
        );
        layers.push(
            Source::Project(root.join("spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nforbidden-files = [\"terms.txt\"]\nforbidden = [\"whitelist\"]\n",
            )
            .expect("parses"),
        );

        let resolved = layers.resolve(None).expect("the settings resolve");

        assert!(resolved.config.forbidden.contains("blacklist"));
        assert!(resolved.config.forbidden.contains("whitelist"));
        assert!(resolved.config.forbidden.contains("master"));
        assert!(resolved.config.forbidden.contains("SLAVE"));
        assert_eq!(resolved.config.forbidden_files, [root.join("terms.txt")]);
    }

    #[test]
    fn a_forbidden_file_entry_with_internal_whitespace_is_refused() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("terms.txt"), "two words\n").expect("forbidden file");

        let mut layers = Layers::new();
        layers.push(
            Source::Project(root.join("spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nforbidden-files = [\"terms.txt\"]\n",
            )
            .expect("parses"),
        );

        let error = layers.resolve(None).expect_err("a multi-word term is refused");
        assert!(error.to_string().contains("one non-whitespace token"), "{error}");
    }

    #[test]
    fn sic_suppression_defaults_on_for_english_and_off_otherwise() {
        let english = Layers::new().resolve(None).expect("the default settings resolve");
        assert!(english.config.sic_suppression, "the default en_US enables the convention");

        let mut german = Layers::new();
        german.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(Utf8Path::new("spellotron.toml"), "[dictionary]\nlanguage = \"de_DE\"\n").expect("parses"),
        );
        assert!(
            !german.resolve(None).expect("resolves").config.sic_suppression,
            "a non-English first language disables the convention"
        );

        // The first configured language decides, even when English is present later.
        let mut mixed = Layers::new();
        mixed.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[dictionary]\nlanguage = [\"de_DE\", \"en_US\"]\n",
            )
            .expect("parses"),
        );
        assert!(!mixed.resolve(None).expect("resolves").config.sic_suppression);
    }

    #[test]
    fn an_explicit_sic_suppression_setting_overrides_the_language_default() {
        let mut layers = Layers::new();
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[dictionary]\nlanguage = \"de_DE\"\n[options]\nsic-suppression = true\n",
            )
            .expect("parses"),
        );

        assert!(
            layers.resolve(None).expect("resolves").config.sic_suppression,
            "an explicit true wins over the non-English default"
        );
    }

    #[test]
    fn replacement_files_merge_across_layers_and_the_later_entry_wins() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("user.csv"), "whitelist,allowlist\nbehaviour,behavior\n").expect("user replacements");
        fs::write(root.join("project.csv"), "whitelist,permit list\n").expect("project replacements");

        let mut layers = Layers::new();

        layers.push(
            Source::User(root.join("user.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nreplacement-files = [\"user.csv\"]\n",
            )
            .expect("the user's file parses"),
        );

        layers.push(
            Source::Project(root.join("spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nreplacement-files = [\"project.csv\"]\n",
            )
            .expect("the project's file parses"),
        );

        let resolved = layers.resolve(None).expect("the settings resolve");

        assert_eq!(resolved.config.replacements.get("behaviour").map(String::as_str), Some("behavior"));
        assert_eq!(
            resolved.config.replacements.get("whitelist").map(String::as_str),
            Some("permit list")
        );
        assert_eq!(resolved.config.replacement_files, [root.join("user.csv"), root.join("project.csv")]);
    }

    #[test]
    fn vocabulary_maps_accumulate_and_higher_layers_win() {
        let mut layers = Layers::new();
        layers.push(
            Source::User(Utf8PathBuf::from("/user/spellotron.toml")),
            parse(
                Utf8Path::new("user.toml"),
                r#"
[vocabulary]
corrections = { recieve = "retrieve", aache = ["ache", "cache"] }
replacements = { whitelist = "permit list" }
"#,
            )
            .expect("the user's file parses"),
        );
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(
                Utf8Path::new("project.toml"),
                r#"
[vocabulary]
corrections = { recieve = "receive" }
replacements = { whitelist = "allowlist", blacklist = "denylist" }
"#,
            )
            .expect("the project's file parses"),
        );

        let resolved = layers.resolve(None).expect("the settings resolve");

        assert_eq!(resolved.config.corrections["recieve"], ["receive"]);
        assert_eq!(resolved.config.corrections["aache"], ["ache", "cache"]);
        assert_eq!(resolved.config.replacements["whitelist"], "allowlist");
        assert_eq!(resolved.config.replacements["blacklist"], "denylist");
        assert!(
            resolved
                .explanations
                .iter()
                .any(|entry| entry.key == "vocabulary.corrections" && entry.value.contains("aache")),
            "inline corrections appear in config explain"
        );
    }

    #[test]
    fn malformed_replacements_name_the_setting() {
        let mut layers = Layers::new();
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(Utf8Path::new("project.toml"), "[vocabulary]\nreplacements = { whitelist = \"\" }\n").expect("the file parses"),
        );

        let error = layers.resolve(None).expect_err("an empty replacement is invalid");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "vocabulary.replacements"));
    }

    #[test]
    fn a_replacement_word_containing_whitespace_is_rejected() {
        let mut layers = Layers::new();
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(Utf8Path::new("project.toml"), "[vocabulary]\nreplacements = { \"a b\" = \"c\" }\n").expect("the file parses"),
        );

        let error = layers.resolve(None).expect_err("a word with whitespace is invalid");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "vocabulary.replacements"));
        assert!(error.to_string().contains("non-whitespace token"), "{error}");
    }

    #[test]
    fn a_replacement_naming_more_than_one_alternative_is_rejected() {
        let mut layers = Layers::new();
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(
                Utf8Path::new("project.toml"),
                "[vocabulary]\nreplacements = { whitelist = \"allow,permit\" }\n",
            )
            .expect("the file parses"),
        );

        let error = layers.resolve(None).expect_err("a comma-separated replacement is invalid");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "vocabulary.replacements"));
        assert!(error.to_string().contains("exactly one replacement"), "{error}");
    }

    #[test]
    fn a_replacement_containing_a_line_break_is_rejected() {
        let mut layers = Layers::new();
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(
                Utf8Path::new("project.toml"),
                "[vocabulary]\nreplacements = { whitelist = \"allow\\nlist\" }\n",
            )
            .expect("the file parses"),
        );

        let error = layers.resolve(None).expect_err("a replacement with a line break is invalid");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "vocabulary.replacements"));
        assert!(error.to_string().contains("line break"), "{error}");
    }

    #[test]
    fn every_accumulating_setting_combines_lower_and_higher_layers() {
        let mut layers = Layers::new();
        layers.push(
            Source::User(Utf8PathBuf::from("/user/spellotron.toml")),
            parse(
                Utf8Path::new("user.toml"),
                r#"
[dictionary]
search-paths = ["user-search"]
[vocabulary]
word-files = ["user-words"]
words = ["userword"]
correction-files = ["user-corrections"]
domain-vocabularies = ["code"]
[files]
syntax = { "*.user" = "rust", "*.shared" = "python" }
[options]
skip-patterns = ["user-pattern"]
"#,
            )
            .expect("the user's file parses"),
        );
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            parse(
                Utf8Path::new("project.toml"),
                r#"
[dictionary]
search-paths = ["project-search"]
[vocabulary]
word-files = ["project-words"]
words = ["projectword"]
correction-files = ["project-corrections"]
domain-vocabularies = ["rust"]
[files]
syntax = { "*.project" = "markdown", "*.shared" = "rust" }
[options]
skip-patterns = ["project-pattern"]
"#,
            )
            .expect("the project's file parses"),
        );

        let config = layers.resolve(None).expect("the settings resolve").config;

        assert_eq!(
            config.search_paths,
            [Utf8PathBuf::from("/user/user-search"), Utf8PathBuf::from("/project/project-search")]
        );
        assert_eq!(
            config.word_files,
            [Utf8PathBuf::from("/user/user-words"), Utf8PathBuf::from("/project/project-words")]
        );
        assert_eq!(config.domain_vocabularies, ["code", "rust"]);
        assert_eq!(config.words, ["userword", "projectword"]);
        assert_eq!(
            config.correction_files,
            [
                Utf8PathBuf::from("/user/user-corrections"),
                Utf8PathBuf::from("/project/project-corrections")
            ]
        );
        assert_eq!(config.syntax.get("*.user").map(String::as_str), Some("rust"));
        assert_eq!(config.syntax.get("*.project").map(String::as_str), Some("markdown"));
        assert_eq!(config.syntax.get("*.shared").map(String::as_str), Some("rust"));
        assert_eq!(config.skip_patterns, ["user-pattern", "project-pattern"]);
    }

    #[test]
    fn an_invalid_skip_pattern_inside_an_override_is_reported_when_layers_are_validated() {
        let mut layers = Layers::new();
        layers.push(
            Source::Project(Utf8PathBuf::from("/project/spellotron.toml")),
            RawConfig {
                overrides: vec![RawOverride {
                    paths: vec![String::from("tests/**")],
                    options: Some(RawOptions {
                        skip_patterns: Some(vec![String::from("(unclosed")]),
                        ..RawOptions::default()
                    }),
                    dictionary: None,
                    vocabulary: None,
                    views: None,
                }],
                ..RawConfig::default()
            },
        );

        let error = layers.validate().expect_err("the invalid override pattern is refused");

        assert!(error.to_string().contains("valid regular expression"), "{error}");
    }

    #[test]
    fn project_word_file_ignores_layers_that_are_neither_a_project_nor_a_manifest() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        let confined = ProjectRoot::new(&root).expect("project root");
        let mut layers = Layers::new();
        layers.push(
            Source::User(Utf8PathBuf::from("/home/user/spellotron.toml")),
            RawConfig {
                vocabulary: Some(RawVocabulary {
                    word_files: Some(vec![Utf8PathBuf::from("user-words.txt")]),
                    ..RawVocabulary::default()
                }),
                ..RawConfig::default()
            },
        );

        assert_eq!(layers.project_word_file(&confined).expect("resolved"), None);
    }

    #[test]
    fn project_word_file_refuses_an_absolute_path_outside_the_project() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        let confined = ProjectRoot::new(&root).expect("project root");
        let mut layers = Layers::new();
        layers.push(
            Source::Project(root.join("spellotron.toml")),
            RawConfig {
                vocabulary: Some(RawVocabulary {
                    word_files: Some(vec![Utf8PathBuf::from("/elsewhere/words.txt")]),
                    ..RawVocabulary::default()
                }),
                ..RawConfig::default()
            },
        );

        let error = layers.project_word_file(&confined).expect_err("outside destination is refused");
        assert!(error.to_string().contains("vocabulary.word-files"), "{error}");
    }

    #[test]
    fn repository_auxiliary_paths_cannot_escape_the_project() {
        let guard = TempDir::new().expect("project directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        let outside = TempDir::new().expect("outside directory");
        let outside_path = Utf8PathBuf::from_path_buf(outside.path().to_path_buf()).expect("UTF-8 path");
        fs::write(outside_path.join("secret"), "DO-NOT-DISCLOSE").expect("outside sentinel");
        let confined = ProjectRoot::new(&root).expect("project root");

        let cases = [
            (
                "dictionary.search-paths",
                format!("[dictionary]\nsearch-paths = [\"{outside_path}/secret\"]\n"),
            ),
            (
                "vocabulary.correction-files",
                "[vocabulary]\ncorrection-files = [\"../secret\"]\n".to_owned(),
            ),
            (
                "vocabulary.replacement-files",
                format!("[vocabulary]\nreplacement-files = [\"{outside_path}/secret\"]\n"),
            ),
            ("vocabulary.word-files", "[vocabulary]\nword-files = [\"../secret\"]\n".to_owned()),
        ];

        for (key, text) in cases {
            let mut layers = Layers::new();
            layers.push(
                Source::Project(root.join("spellotron.toml")),
                parse(&root.join("spellotron.toml"), &text).expect("configuration parses"),
            );

            let error = layers.resolve_in(&confined, None).expect_err("outside path is refused");
            let message = error.to_string();
            assert!(message.contains(key), "{message}");
            assert!(!message.contains("DO-NOT-DISCLOSE"), "{message}");
        }
    }

    #[test]
    fn user_override_auxiliary_paths_keep_user_trust_while_project_overrides_are_confined() {
        let project_guard = TempDir::new().expect("project directory");
        let project = Utf8PathBuf::from_path_buf(project_guard.path().to_path_buf()).expect("UTF-8 path");
        let user_guard = TempDir::new().expect("user configuration directory");
        let user = Utf8PathBuf::from_path_buf(user_guard.path().to_path_buf()).expect("UTF-8 path");
        let confined = ProjectRoot::new(&project).expect("project root");

        let override_with = |word_file: Utf8PathBuf| RawConfig {
            overrides: vec![RawOverride {
                paths: vec![String::from("src/**")],
                options: None,
                dictionary: None,
                vocabulary: Some(RawVocabulary {
                    word_files: Some(vec![word_file]),
                    ..RawVocabulary::default()
                }),
                views: None,
            }],
            ..RawConfig::default()
        };

        let mut user_layers = Layers::new();
        user_layers.push(
            Source::User(user.join("spellotron.toml")),
            override_with(Utf8PathBuf::from("words.txt")),
        );

        let resolved = user_layers
            .resolve_in(&confined, Some(Utf8Path::new("src/lib.rs")))
            .expect("a user override may name the user's auxiliary file");
        assert_eq!(resolved.config.word_files, [user.join("words.txt")]);

        let plan = ResolutionPlan::new(&user_layers, confined.clone()).expect("resolution plan");
        let key = plan.matching(Utf8Path::new("src/lib.rs")).expect("matching overrides");
        assert_eq!(
            plan.resolve(&key).expect("planned user override").word_files,
            [user.join("words.txt")]
        );

        let mut project_layers = Layers::new();
        project_layers.push(
            Source::Project(project.join("spellotron.toml")),
            override_with(user.join("words.txt")),
        );
        let error = project_layers
            .resolve_in(&confined, Some(Utf8Path::new("src/lib.rs")))
            .expect_err("a project override remains confined");
        assert!(error.to_string().contains("vocabulary.word-files"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn repository_auxiliary_paths_cannot_follow_a_symlink_outside() {
        use std::os::unix::fs::symlink;

        let guard = TempDir::new().expect("project directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        let outside = TempDir::new().expect("outside directory");
        symlink(outside.path(), root.join("escape")).expect("escaping symlink");
        let confined = ProjectRoot::new(&root).expect("project root");

        for (key, line) in [
            ("dictionary.search-paths", "[dictionary]\nsearch-paths = [\"escape\"]\n"),
            (
                "vocabulary.correction-files",
                "[vocabulary]\ncorrection-files = [\"escape/secret\"]\n",
            ),
            (
                "vocabulary.replacement-files",
                "[vocabulary]\nreplacement-files = [\"escape/secret\"]\n",
            ),
            ("vocabulary.word-files", "[vocabulary]\nword-files = [\"escape/secret\"]\n"),
        ] {
            let mut layers = Layers::new();
            layers.push(
                Source::Project(root.join("spellotron.toml")),
                parse(&root.join("spellotron.toml"), line).expect("configuration parses"),
            );

            let error = layers.resolve_in(&confined, None).expect_err("symlink escape is refused");
            assert!(error.to_string().contains(key), "{error}");
        }
    }

    #[test]
    fn an_override_typed_at_the_command_line_has_no_file_to_name() {
        let mut layers = Layers::new();
        layers.push(Source::CommandLine, with_override(&["tests/**"]));

        assert_eq!(
            decided_by(&layers, "tests/a.rs", "options.min-length"),
            Source::Override {
                file: Utf8PathBuf::new(),
                selector: String::from("tests/**"),
            }
        );
    }

    #[test]
    fn an_override_within_an_override_layer_still_names_the_file_it_was_written_in() {
        let mut layers = Layers::new();
        layers.push(
            Source::Override {
                file: Utf8PathBuf::from("/repo/spellotron.toml"),
                selector: String::from("crates/**"),
            },
            with_override(&["tests/**"]),
        );

        assert_eq!(
            decided_by(&layers, "tests/a.rs", "options.min-length"),
            Source::Override {
                file: Utf8PathBuf::from("/repo/spellotron.toml"),
                selector: String::from("tests/**"),
            }
        );
    }

    #[test]
    fn a_path_pattern_that_is_not_a_glob_is_reported_against_the_setting_that_holds_it() {
        let mut layers = Layers::new();
        layers.push(Source::Project(Utf8PathBuf::from("spellotron.toml")), with_override(&["src/a[b"]));

        let error = layers
            .resolve(Some(Utf8Path::new("src/a.rs")))
            .expect_err("an unclosed character class is not a glob");
        let message = error.to_string();

        assert!(message.contains("overrides.paths"), "{message}");
        assert!(message.contains("src/a[b"), "{message}");
    }

    #[test]
    fn a_path_pattern_too_large_to_compile_is_reported_against_the_setting_that_holds_it() {
        // The matcher refuses a pattern whose automaton would be enormous, and that refusal has
        // to reach the reader as the setting it came from rather than as a file that quietly
        // stopped matching.
        let enormous = "?".repeat(200_000);
        let mut layers = Layers::new();
        layers.push(Source::Project(Utf8PathBuf::from("spellotron.toml")), with_override(&[&enormous]));

        let error = layers
            .resolve(Some(Utf8Path::new("src/a.rs")))
            .expect_err("the pattern is too large to compile");

        assert!(error.to_string().contains("overrides.paths"), "{error}");
    }

    #[test]
    fn a_relative_path_from_the_command_line_is_left_as_it_was_typed() {
        // A path typed at a shell means what the shell means by it, so the caller resolves it
        // against the working directory rather than against a configuration file.
        let mut layers = Layers::new();
        layers.push(
            Source::CommandLine,
            RawConfig {
                vocabulary: Some(RawVocabulary {
                    word_files: Some(vec![Utf8PathBuf::from("lists/extra.txt")]),
                    ..RawVocabulary::default()
                }),
                ..RawConfig::default()
            },
        );

        let resolved = layers.resolve(None).expect("the settings resolve");

        assert_eq!(resolved.config.word_files, [Utf8PathBuf::from("lists/extra.txt")]);
    }

    #[test]
    fn a_string_setting_is_explained_the_way_it_would_be_written_in_a_file() {
        assert_eq!(String::from("en_US").render(), "\"en_US\"");
    }

    #[test]
    fn explained_string_path_array_and_map_values_round_trip_through_configuration() {
        let sensitive = "quote \" slash \\ controls \u{0008}\u{001f}\nmultiline";
        let token = "quote\"\\token";
        let languages = vec![sensitive.to_owned()];
        let paths = vec![Utf8PathBuf::from(sensitive)];
        let excludes = vec![sensitive.to_owned()];
        let corrections = BTreeMap::from([(token.to_owned(), vec![token.to_owned()])]);
        let text = format!(
            "[dictionary]\nlanguage = {}\nsearch-paths = {}\n\
             [files]\nexclude = {}\n\
             [vocabulary]\ncorrections = {}\n",
            languages.render(),
            paths.render(),
            excludes.render(),
            corrections.render()
        );
        let mut layers = Layers::new();
        layers.push(
            Source::Project(Utf8PathBuf::from("spellotron.toml")),
            parse(Utf8Path::new("spellotron.toml"), &text).expect("the rendered values parse"),
        );

        let resolved = layers.resolve(None).expect("the rendered values resolve");

        assert_eq!(resolved.config.languages, [sensitive]);
        assert_eq!(resolved.config.search_paths, [Utf8PathBuf::from(".").join(sensitive)]);
        assert_eq!(resolved.config.exclude, [sensitive]);
        assert_eq!(resolved.config.corrections[token], [token]);
    }

    #[test]
    fn malformed_replacement_rows_name_the_file_and_line() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("replacements.csv"), "   ,replacement\n").expect("replacement file");
        let mut layers = Layers::new();
        layers.push(
            Source::Project(root.join("spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nreplacement-files = [\"replacements.csv\"]\n",
            )
            .expect("configuration parses"),
        );

        let error = layers.resolve(None).expect_err("an unmatchable key is refused");

        assert!(error.to_string().contains("replacements.csv"), "{error}");
        assert!(error.to_string().contains("line 1"), "{error}");
    }

    #[test]
    fn a_replacement_file_that_does_not_exist_is_reported_as_an_io_error() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        let mut layers = Layers::new();
        layers.push(
            Source::Project(root.join("spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nreplacement-files = [\"missing.csv\"]\n",
            )
            .expect("configuration parses"),
        );

        let error = layers.resolve(None).expect_err("a missing replacement file is an error");

        assert!(matches!(&error, Error::Io { .. }), "{error}");
        assert!(error.to_string().contains("missing.csv"), "{error}");
    }

    #[test]
    fn blank_lines_and_comments_in_a_replacement_file_are_skipped() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("replacements.csv"), "# a comment\n\n   \nwhitelist,allowlist\n").expect("replacement file");
        let mut layers = Layers::new();
        layers.push(
            Source::Project(root.join("spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nreplacement-files = [\"replacements.csv\"]\n",
            )
            .expect("configuration parses"),
        );

        let resolved = layers.resolve(None).expect("blank lines and comments do not stop parsing");

        assert_eq!(resolved.config.replacements.get("whitelist").map(String::as_str), Some("allowlist"));
    }

    #[test]
    fn a_replacement_file_row_missing_a_comma_names_the_expected_shape() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("replacements.csv"), "whitelist\n").expect("replacement file");
        let mut layers = Layers::new();
        layers.push(
            Source::Project(root.join("spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nreplacement-files = [\"replacements.csv\"]\n",
            )
            .expect("configuration parses"),
        );

        let error = layers.resolve(None).expect_err("a row without a comma is refused");

        assert!(error.to_string().contains("expected `word,replacement`"), "{error}");
    }

    #[test]
    fn a_replacement_file_row_with_an_empty_replacement_is_refused() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("replacements.csv"), "whitelist,\n").expect("replacement file");
        let mut layers = Layers::new();
        layers.push(
            Source::Project(root.join("spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nreplacement-files = [\"replacements.csv\"]\n",
            )
            .expect("configuration parses"),
        );

        let error = layers.resolve(None).expect_err("a row with an empty replacement is refused");

        assert!(error.to_string().contains("the replacement must not be empty"), "{error}");
    }

    #[test]
    fn a_replacement_file_row_naming_more_than_one_alternative_is_refused() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("replacements.csv"), "whitelist,allow,permit\n").expect("replacement file");
        let mut layers = Layers::new();
        layers.push(
            Source::Project(root.join("spellotron.toml")),
            parse(
                Utf8Path::new("spellotron.toml"),
                "[vocabulary]\nreplacement-files = [\"replacements.csv\"]\n",
            )
            .expect("configuration parses"),
        );

        let error = layers.resolve(None).expect_err("a row naming two replacements is refused");

        assert!(error.to_string().contains("exactly one replacement"), "{error}");
    }

    #[test]
    fn all_matching_overrides_apply_above_later_base_layers_and_below_the_command_line() {
        fn layer(base: usize, override_value: Option<usize>) -> RawConfig {
            RawConfig {
                options: Some(RawOptions {
                    min_length: Some(base),
                    ..RawOptions::default()
                }),
                overrides: override_value
                    .map(|value| {
                        vec![RawOverride {
                            paths: vec![String::from("src/**")],
                            options: Some(RawOptions {
                                min_length: Some(value),
                                ..RawOptions::default()
                            }),
                            dictionary: None,
                            vocabulary: None,
                            views: None,
                        }]
                    })
                    .unwrap_or_default(),
                ..RawConfig::default()
            }
        }

        let mut layers = Layers::new();
        layers.push(Source::User(Utf8PathBuf::from("user.toml")), layer(2, Some(3)));
        layers.push(Source::Manifest(Utf8PathBuf::from("Cargo.toml")), layer(4, Some(5)));
        layers.push(Source::Project(Utf8PathBuf::from("spellotron.toml")), layer(6, Some(7)));

        let overridden = layers.resolve(Some(Utf8Path::new("src/lib.rs"))).expect("resolved");
        assert_eq!(overridden.config.min_length, 7);
        assert!(matches!(
            overridden
                .explanations
                .iter()
                .find(|entry| entry.key == "options.min-length")
                .map(|entry| &entry.source),
            Some(Source::Override { file, .. }) if file == Utf8Path::new("spellotron.toml")
        ));

        layers.push(Source::CommandLine, layer(8, None));
        let command_line = layers.resolve(Some(Utf8Path::new("src/lib.rs"))).expect("resolved");
        assert_eq!(command_line.config.min_length, 8);
    }
}
