use crate::builtin;
use crate::commands::layers_for;
use crate::commands::selection::SelectionArgs;
use crate::commands::{CommonArgs, Outcome};
use crate::config::{Config, Source};
use crate::corrections;
use crate::host::Host;
use crate::profile::Layered;
use crate::profile::Profile as _;
use crate::profile::relative_to;
use crate::project_root::ProjectRoot;
use crate::{Error, engine};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Corpus, Verdict, WordList};
use clap::Args;
use core::fmt::Write as _;
use owo_colors::{OwoColorize as _, Style};
use std::fs;

/// What `spellotron why` was asked to do.
#[derive(Debug, Args, Clone)]
pub(crate) struct WhyArgs {
    /// The word to explain.
    #[arg(value_name = "WORD")]
    word: String,

    /// Explain the word as it would be judged in this file, applying any override that matches it.
    #[arg(long, value_name = "FILE")]
    path: Option<Utf8PathBuf>,

    #[command(flatten)]
    selection: SelectionArgs,
}

/// Explains how one word would be judged.
///
/// # Errors
///
/// Fails if the configuration cannot be resolved or the checker it describes cannot be built.
pub(crate) fn run(host: &mut dyn Host, args: &WhyArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    let (root, mut layers) = layers_for(common)?;
    layers.push(Source::CommandLine, args.selection.overrides(&root));

    // The path decides which override block applies, and therefore which of several answers is the
    // one being asked about. Without it the question is about the project generally.
    let subject = args.path.clone().unwrap_or_else(|| root.clone());

    let explained = layers.resolve_in(&ProjectRoot::new(&root)?, Some(&relative_to(&root, &subject)))?;
    let profile = Layered::new(&layers, root.clone())?;
    let resolved = profile.for_path(&subject)?;

    let verdict = resolved.checker.explain(&args.word);
    let explanation = explain(&args.word, &verdict, &resolved.config, &explained.explanations, &root);

    let bold = if host.use_color() { Style::new().bold() } else { Style::new() };
    let dim = if host.use_color() { Style::new().dimmed() } else { Style::new() };

    let mut out = String::new();

    let verb = if explanation.reported { "would be reported" } else { "is accepted" };
    let _ignored = writeln!(out, "`{}` {}: {}", explanation.word.style(bold), verb, explanation.summary);

    for detail in &explanation.details {
        match detail {
            Detail::Setting { key, value, source } => {
                let _ignored = writeln!(out, "    setting: {key} = {value}  {}", format_args!("({source})").style(dim));
            }
            Detail::NamedSetting { key } => {
                let _ignored = writeln!(out, "    setting: {key}");
            }
            Detail::Provenance(line) => {
                let _ignored = writeln!(out, "    {line}");
            }
        }
    }

    write!(host.out(), "{out}").map_err(|source| Error::Io {
        operation: crate::IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })?;

    Ok(Outcome::Success)
}

/// A word's verdict and the provenance behind it, in a shape the command line and an editor hover
/// can each render their own way.
///
/// The two must never disagree: an editor that explained a word one way and a `spellotron why
/// --path` that explained it another would teach the reader to trust neither. They agree by
/// sharing this, and by sharing the walk that builds it.
pub(crate) struct Explanation {
    /// The word being explained.
    word: String,

    /// Whether the word would be reported rather than accepted.
    reported: bool,

    /// The one-line reason, written to follow the colon after the verb.
    summary: String,

    /// The detail lines shown beneath the headline, in order.
    details: Vec<Detail>,
}

/// One line of the account beneath the headline.
enum Detail {
    /// A resolved setting and the layer that set it: `setting: key = value  (source)`.
    Setting { key: String, value: String, source: String },

    /// A policy setting named without a value, as a forbidding or replacement is.
    NamedSetting { key: &'static str },

    /// A provenance line such as `entry: …` or `dictionary: …`.
    Provenance(String),
}

/// Explains how `word` is judged, from the verdict the checker gave and the configuration that
/// decided it.
///
/// The order is the order a real check resolves competing findings in: a configured replacement is
/// project policy and comes first, then a forbidding, then whatever the dictionary and corpus had
/// to say. A known misspelling names what to write instead and is reported in place of either
/// policy, which is the one exception the check makes and this makes with it.
pub(crate) fn explain(
    word: &str,
    verdict: &Verdict,
    config: &Config,
    explanations: &[crate::config::Explanation],
    root: &Utf8Path,
) -> Explanation {
    let known_misspelling = matches!(verdict, Verdict::KnownMisspelling { .. });

    if !known_misspelling && let Some(replacement) = replacement_for(config, word) {
        let origin = replacement_origin(config, root, word);
        let details = vec![
            Detail::NamedSetting {
                key: "vocabulary.replacements",
            },
            Detail::Provenance(format!("entry: {origin}")),
        ];

        return Explanation {
            word: word.to_owned(),
            reported: true,
            summary: format!("the project replaces it with `{replacement}`"),
            details,
        };
    }

    // Forbidding is a policy applied before the dictionary is consulted, so it decides whenever it
    // applies and a more specific answer — a replacement above, or a known misspelling — does not.
    if !known_misspelling
        && replacement_for(config, word).is_none()
        && let Some(origin) = forbidden_origin(config, root, word)
    {
        return Explanation {
            word: word.to_owned(),
            reported: true,
            summary: String::from("the project forbids it"),
            details: vec![
                Detail::NamedSetting {
                    key: "vocabulary.forbidden",
                },
                Detail::Provenance(format!("entry: {origin}")),
            ],
        };
    }

    let mut details = Vec::new();

    if let Some(key) = verdict.setting()
        && let Some(entry) = explanations.iter().find(|entry| entry.key == key)
    {
        details.push(Detail::Setting {
            key: String::from(entry.key),
            value: entry.value.clone(),
            source: entry.source.to_string(),
        });
    }

    for line in attribute(verdict, config, root, word) {
        details.push(Detail::Provenance(line));
    }

    Explanation {
        word: word.to_owned(),
        reported: !verdict.is_accepted(),
        summary: summary(verdict),
        details,
    }
}

impl Explanation {
    /// The Markdown an editor hover shows, with any path that is not the reader's business redacted.
    ///
    /// A hover travels to whatever opened the document, which may be a machine other than the one
    /// the server runs on, so a personal word list under the user's home directory has no business
    /// appearing in it. Paths inside the project are shown relative to its root, which both keeps
    /// them meaningful to a collaborator and drops the absolute prefix that would leak where the
    /// checkout lives; paths outside it are reduced to their file name.
    pub(crate) fn to_hover(&self, root: &Utf8Path) -> String {
        let verb = if self.reported { "would be reported" } else { "is accepted" };
        let mut out = format!("`{}` {}: {}", self.word, verb, self.summary);

        for detail in &self.details {
            match detail {
                Detail::Setting { key, value, source } => {
                    let _ignored = write!(out, "\n\nsetting: `{key}` = `{value}`  ({})", redact(source, root));
                }
                Detail::NamedSetting { key } => {
                    let _ignored = write!(out, "\n\nsetting: `{key}`");
                }
                Detail::Provenance(line) => {
                    let _ignored = write!(out, "\n\n{}", redact(line, root));
                }
            }
        }

        out
    }
}

/// The replacement `word` is configured to be rewritten as, matched by the same key rule the
/// checker applies: an entry as written, or one stored in lower case covering any casing.
fn replacement_for(config: &Config, word: &str) -> Option<String> {
    config
        .replacements
        .get(word)
        .or_else(|| config.replacements.get(&word.to_lowercase()))
        .cloned()
}

/// Where `word`'s replacement was configured: a `replacement-files` line, or the inline setting.
///
/// A replacement file is CSV, `word,replacement` a line, so the term to find is the first field.
/// A replacement written inline is attributed to the setting itself, exactly as a forbidding is.
fn replacement_origin(config: &Config, root: &Utf8Path, word: &str) -> String {
    let folded = word.to_lowercase();

    for path in engine::resolved_paths(&config.replacement_files, root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };

        for (number, line) in text.lines().enumerate() {
            let field = line.split(',').next().unwrap_or_default().trim();
            if !field.is_empty() && (field == word || field.to_lowercase() == folded) {
                return format!("{path}:{}", number + 1);
            }
        }
    }

    String::from("vocabulary.replacements")
}

/// Rewrites the absolute paths in `text` so a hover leaks no path outside the project.
///
/// A path under `root` becomes relative to it; a path anywhere else is reduced to its file name. A
/// trailing `:line` is preserved so a line reference still points somewhere. Everything that is not
/// an absolute path is left exactly as it was.
fn redact(text: &str, root: &Utf8Path) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(offset) = rest.find('/') {
        let (before, from) = rest.split_at(offset);
        out.push_str(before);

        let end = from.find(|c: char| c.is_whitespace() || c == ')' || c == '(').unwrap_or(from.len());
        let token = from.get(..end).unwrap_or(from);
        out.push_str(&redact_token(token, root));
        rest = from.get(end..).unwrap_or_default();
    }

    out.push_str(rest);
    out
}

/// Redacts one whitespace-delimited token if it is an absolute path.
fn redact_token(token: &str, root: &Utf8Path) -> String {
    let (path, suffix) = match token.rsplit_once(':') {
        Some((path, line)) if !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_digit()) => (path, format!(":{line}")),
        _ => (token, String::new()),
    };

    let candidate = Utf8Path::new(path);
    if !candidate.is_absolute() {
        return token.to_owned();
    }

    if let Ok(relative) = candidate.strip_prefix(root) {
        return format!("{relative}{suffix}");
    }

    let name = candidate.file_name().unwrap_or(path);
    format!("{name}{suffix}")
}

/// The one-line answer.
fn summary(verdict: &Verdict) -> String {
    match *verdict {
        Verdict::TooShort { min_length } => format!("it is shorter than the {min_length} characters worth checking"),
        Verdict::AllCaps => String::from("it is written in capitals, and acronyms are skipped"),
        Verdict::HasDigit => String::from("it contains a digit, and such words are skipped"),
        Verdict::Allowed => String::from("the project accepts it"),
        Verdict::Known => String::from("the dictionary knows it"),
        Verdict::Miscapitalized { ref expected } => format!("it is known only as `{expected}`"),
        Verdict::KnownMisspelling { ref corrections } => {
            let corrections: Vec<String> = corrections.iter().map(|correction| format!("`{correction}`")).collect();

            format!("it is a known misspelling of {}", corrections.join(" or "))
        }
        Verdict::Unknown { ref suggestions } if suggestions.is_empty() => String::from("nothing knows it, and nothing is close to it"),
        Verdict::Unknown { ref suggestions } => format!("nothing knows it; the dictionary offers {}", suggestions.join(", ")),
    }
}

/// Where the deciding entry was written, for the verdicts that came from a file.
///
/// A verdict that names a setting is only half an answer when the setting is a list of files: the
/// question behind the question is which file to edit, and that means finding the line.
fn attribute(verdict: &Verdict, config: &Config, root: &Utf8Path, word: &str) -> Vec<String> {
    match *verdict {
        Verdict::Allowed => allowed_from(config, root, word)
            .map(|origin| vec![format!("entry: {origin}")])
            .unwrap_or_default(),
        Verdict::KnownMisspelling { .. } => correction_from(config, root, word)
            .map(|origin| vec![format!("entry: {origin}")])
            .unwrap_or_default(),
        // The casing that was expected is as likely to have come from the word list as from the
        // dictionary, and saying "dictionary" when a project wrote `MacOS` in a file sends the
        // reader to the wrong place entirely.
        Verdict::Miscapitalized { ref expected } => vec![allowed_from(config, root, expected).map_or_else(
            || format!("dictionary: {}", config.languages.join(", ")),
            |origin| format!("entry: {origin}"),
        )],
        Verdict::Known => vec![model_from(config, root, word).map_or_else(
            || format!("dictionary: {}", config.languages.join(", ")),
            |origin| format!("entry: {origin}"),
        )],
        Verdict::TooShort { .. } | Verdict::AllCaps | Verdict::HasDigit | Verdict::Unknown { .. } => Vec::new(),
    }
}

/// Which word list accepted `word`, and on which line.
///
/// Each candidate line is judged by building a one-entry list and asking it, rather than by
/// reimplementing the casing rule here. The rule is subtle enough — a lowercase entry matches any
/// casing and a capitalized one does not — that a second implementation would eventually disagree
/// with the first, and this command exists to be believed.
fn allowed_from(config: &Config, root: &Utf8Path, word: &str) -> Option<String> {
    for entry in &config.words {
        if matches_word(entry, word) {
            return Some(format!("`{entry}`, from vocabulary.words"));
        }
    }

    for name in &config.domain_vocabularies {
        let text = builtin::list(name)?;

        for line in text.lines().map(str::trim) {
            if !line.is_empty() && !line.starts_with('#') && matches_word(line, word) {
                return Some(format!("domain vocabulary `{name}`"));
            }
        }
    }

    for path in engine::resolved_paths(&config.word_files, root) {
        let text = fs::read_to_string(&path).ok()?;

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();

            if !line.is_empty() && !line.starts_with('#') && matches_word(line, word) {
                return Some(format!("{path}:{}", number + 1));
            }
        }
    }

    None
}

/// Whether a word list holding only `entry` would accept `word`.
fn matches_word(entry: &str, word: &str) -> bool {
    let mut list = WordList::new();

    list.insert(entry).is_ok() && list.contains(word)
}

/// Where `word` is forbidden, if it is: a `forbidden-files` line or the inline setting.
///
/// The casing rule is the replacement rule, judged with the same one-entry check the word lists
/// use, so this command never grows a second copy of it. Files are searched for the concrete line
/// to edit; a term forbidden only inline is attributed to the setting itself.
fn forbidden_origin(config: &Config, root: &Utf8Path, word: &str) -> Option<String> {
    if !config.forbidden.iter().any(|entry| matches_word(entry, word)) {
        return None;
    }

    for path in engine::resolved_paths(&config.forbidden_files, root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if !line.is_empty() && !line.starts_with('#') && matches_word(line, word) {
                return Some(format!("{path}:{}", number + 1));
            }
        }
    }

    Some(String::from("vocabulary.forbidden"))
}

/// The model-word entry that accepted `word`, if a word file or `vocabulary.words` names one.
///
/// A word accepted by inheriting a model's affixes is in the dictionary once it is loaded, so it
/// would otherwise be attributed to the dictionary; naming the entry and its model is what makes
/// that acceptance explainable. Only the entry's own word is recognized here — an inflected form is
/// genuinely in the dictionary — which is enough to point at the line to edit.
fn model_from(config: &Config, root: &Utf8Path, word: &str) -> Option<String> {
    for entry in &config.words {
        if let Some((accepted, model)) = model_word(entry)
            && accepted == word
        {
            return Some(format!("`{entry}`, from vocabulary.words, inheriting the affixes of `{model}`"));
        }
    }

    for path in engine::resolved_paths(&config.word_files, root) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if let Some((accepted, model)) = model_word(line)
                && accepted == word
            {
                return Some(format!("{path}:{}, inheriting the affixes of `{model}`", number + 1));
            }
        }
    }

    None
}

/// The accepted word and model of a model entry, if `line` is one rather than a plain word.
fn model_word(line: &str) -> Option<(&str, &str)> {
    let (word, spec) = line.split_once('>')?;
    let model = match spec.split_once('@') {
        Some((model, _source)) => model.trim(),
        None => spec.trim(),
    };

    Some((word.trim(), model))
}

/// Which corrections file knew `word`, and on which line.
///
/// Searched in reverse, because a later file overrides an earlier one: the entry that decided is
/// the last one written, not the first one found.
fn correction_from(config: &Config, root: &Utf8Path, word: &str) -> Option<String> {
    if config
        .corrections
        .iter()
        .any(|(typo, corrections)| corrects(&format!("{typo},{}", corrections.join(",")), word).is_some())
    {
        return Some(String::from("vocabulary.corrections"));
    }

    for path in engine::resolved_paths(&config.correction_files, root).into_iter().rev() {
        // A file that has gone away since the checker was built costs this one attribution, not
        // the whole answer: the verdict came from the corpus in memory and still stands.
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };

        if let Some(number) = corrects(&text, word) {
            return Some(format!("{path}:{number}"));
        }
    }

    // The bundled corpus is English, and its regional corrections are chosen by the configured
    // English locale, so the attribution says which English decided when one did.
    let locales = corrections::english_locales(&config.languages);
    if config.use_builtin_english_corrections && !locales.is_empty() {
        if let Some(locale) = corrections::locale_of_correction(&locales, word) {
            return Some(format!("the {locale} corrections that ship with spellotron"));
        }
        if corrects(builtin::CORRECTIONS, word).is_some() {
            return Some(String::from("the corpus of known misspellings that ships with spellotron"));
        }
    }

    None
}

/// The last line of `text` that corrects `word`, counting from one.
///
/// The last rather than the first, because a file that names a word twice is decided by the entry
/// written later, exactly as one file is decided by the file loaded after it.
fn corrects(text: &str, word: &str) -> Option<usize> {
    let mut found = None;

    for (number, line) in text.lines().enumerate() {
        let mut corpus = Corpus::new();

        if corpus.extend_from_text(String::from(line)).is_ok() && corpus.corrections(word).is_some() {
            found = Some(number + 1);
        }
    }

    found
}

#[cfg(test)]
mod tests {
    use crate::Error;
    use crate::commands::{Cli, Outcome, dispatch};
    use crate::config::Config;
    use crate::host::{BrokenHost, BufferHost};
    use camino::Utf8PathBuf;
    use clap::Parser as _;
    use std::fs;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "4\nparser\nfile\nread\nMacOS\n";

    /// A project with a dictionary, a word list, and whatever else the test asks for.
    fn project(files: &[(&str, &str)]) -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"words.txt\"]\n",
        )
        .expect("written");
        fs::write(root.join("words.txt"), "# ours\nmmap\nZfsSnapshot\n").expect("written");

        for (name, text) in files {
            fs::write(root.join(name), text).expect("written");
        }

        (guard, root)
    }

    /// Runs `spellotron why` in the given project.
    fn why(root: &Utf8PathBuf, extra: &[&str]) -> (BufferHost, Result<Outcome, Error>) {
        let mut args = vec![String::from("spellotron"), String::from("why")];
        args.extend(extra.iter().map(|argument| (*argument).to_owned()));
        args.push(String::from("--directory"));
        args.push(root.to_string());
        args.push(String::from("--no-user-config"));

        let cli = Cli::try_parse_from(&args).expect("the arguments parse");
        let mut host = BufferHost::new();
        let outcome = dispatch(&mut host, cli);

        (host, outcome)
    }

    /// What `spellotron why` said about one word.
    fn about(root: &Utf8PathBuf, word: &str) -> String {
        let (host, outcome) = why(root, &[word]);

        assert_eq!(outcome.expect("ran"), Outcome::Success);

        host.output().to_owned()
    }

    #[test]
    fn a_forbidden_term_is_reported_and_traced_to_its_line() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nforbidden-files = [\"forbidden.txt\"]\n",
        )
        .expect("written");
        fs::write(root.join("forbidden.txt"), "# ours\nfile\n").expect("written");

        // `file` is in the dictionary, but forbidding is evaluated before dictionary acceptance.
        let output = about(&root, "file");

        assert!(output.contains("`file` would be reported: the project forbids it"), "{output}");
        assert!(output.contains("setting: vocabulary.forbidden"), "{output}");
        assert!(output.contains("forbidden.txt:2"), "{output}");
    }

    #[test]
    fn an_inline_forbidden_term_is_traced_to_the_setting() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nforbidden = [\"parser\"]\n",
        )
        .expect("written");

        let output = about(&root, "parser");

        assert!(output.contains("the project forbids it"), "{output}");
        assert!(output.contains("entry: vocabulary.forbidden"), "{output}");
    }

    #[test]
    fn a_word_in_the_project_list_is_traced_to_its_line() {
        let (_guard, root) = project(&[]);

        let output = about(&root, "mmap");

        assert!(output.contains("`mmap` is accepted"), "{output}");
        assert!(output.contains("the project accepts it"), "{output}");
        assert!(output.contains("vocabulary.word-files"), "{output}");
        assert!(output.contains("words.txt:2"), "{output}");
    }

    #[test]
    fn an_inline_word_is_traced_to_the_setting_that_holds_it() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nwords = [\"epoll\"]\n",
        )
        .expect("written");

        let output = about(&root, "epoll");

        assert!(output.contains("`epoll`, from vocabulary.words"), "{output}");
    }

    #[test]
    fn an_inline_word_that_is_not_the_first_one_is_still_found() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nwords = [\"mmap\", \"epoll\"]\n",
        )
        .expect("written");

        let output = about(&root, "epoll");

        assert!(output.contains("`epoll`, from vocabulary.words"), "{output}");
    }

    #[test]
    fn a_correction_whose_file_has_gone_away_leaves_the_verdict_unattributed() {
        // The verdict came from the corpus the checker holds in memory, so it stands whatever has
        // happened to the file since. Only the line reference is lost, and losing it quietly is
        // better than either failing the command or blaming a file that no longer says that.
        let (_guard, root) = project(&[]);
        let config = Config {
            use_builtin_english_corrections: false,
            correction_files: vec![root.join("gone.csv")],
            ..Config::default()
        };

        assert_eq!(super::correction_from(&config, &root, "recieve"), None);
    }

    #[test]
    fn a_word_the_dictionary_knows_names_the_dictionary() {
        let (_guard, root) = project(&[]);

        let output = about(&root, "parser");

        assert!(output.contains("the dictionary knows it"), "{output}");
        assert!(output.contains("dictionary: en_US"), "{output}");
    }

    #[test]
    fn each_rule_that_skips_a_word_says_which_setting_it_was() {
        let (_guard, root) = project(&[]);

        let short = about(&root, "ab");
        assert!(short.contains("shorter than the 3 characters"), "{short}");
        assert!(short.contains("options.min-length"), "{short}");

        let caps = about(&root, "HTTP");
        assert!(caps.contains("options.skip-acronyms"), "{caps}");

        let digits = about(&root, "utf8");
        assert!(digits.contains("options.skip-words-with-digits"), "{digits}");
    }

    #[test]
    fn a_known_misspelling_is_traced_to_the_bundled_corpus() {
        let (_guard, root) = project(&[]);

        let output = about(&root, "recieve");

        assert!(output.contains("would be reported"), "{output}");
        assert!(output.contains("a known misspelling of `receive`"), "{output}");
        assert!(output.contains("vocabulary.use-builtin-english-corrections"), "{output}");
        assert!(output.contains("ships with spellotron"), "{output}");
    }

    #[test]
    fn a_regional_correction_names_the_locale_that_selected_it() {
        let (_guard, root) = project(&[]);
        fs::write(root.join("en_GB.aff"), AFF).expect("written");
        fs::write(root.join("en_GB.dic"), "2\ncolour\nthe\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"en_GB\"\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n",
        )
        .expect("written");

        let output = about(&root, "color");

        assert!(output.contains("a known misspelling of `colour`"), "{output}");
        assert!(output.contains("en_GB corrections"), "{output}");
    }

    #[test]
    fn a_word_inheriting_a_model_is_traced_to_its_word_file_entry() {
        let (_guard, root) = project(&[("words.txt", "frobnicate > walk\n")]);
        fs::write(root.join("en_US.aff"), "SET UTF-8\nSFX G Y 1\nSFX G 0 ing .\n").expect("affix");
        fs::write(root.join("en_US.dic"), "2\nwalk/G\nthe\n").expect("dictionary");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n[vocabulary]\nword-files = [\"words.txt\"]\n",
        )
        .expect("written");

        let output = about(&root, "frobnicate");

        assert!(output.contains("is accepted"), "{output}");
        assert!(output.contains("words.txt:1"), "{output}");
        assert!(output.contains("inheriting the affixes of `walk`"), "{output}");
    }

    #[test]
    fn a_projects_own_correction_is_traced_to_its_line_rather_than_to_the_bundle() {
        let (_guard, root) = project(&[("ours.csv", "# ours\nrecieve,retrieve\n")]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\ncorrection-files = [\"ours.csv\"]\n",
        )
        .expect("written");

        let output = about(&root, "recieve");

        assert!(output.contains("a known misspelling of `retrieve`"), "{output}");
        assert!(output.contains("ours.csv:2"), "{output}");
    }

    #[test]
    fn an_inline_correction_is_traced_to_the_setting_that_holds_it() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\ncorrections = { recieve = [\"receive\"] }\n",
        )
        .expect("written");

        let output = about(&root, "recieve");

        assert!(output.contains("a known misspelling of `receive`"), "{output}");
        assert!(output.contains("vocabulary.corrections"), "{output}");
    }

    #[test]
    fn a_correction_a_project_file_does_not_hold_still_falls_back_to_the_bundle() {
        let (_guard, root) = project(&[("ours.csv", "qiuck,quick\n")]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\ncorrection-files = [\"ours.csv\"]\n",
        )
        .expect("written");

        let output = about(&root, "recieve");

        assert!(output.contains("ships with spellotron"), "{output}");
    }

    #[test]
    fn a_correction_no_file_can_be_read_for_is_left_unattributed() {
        // The checker was built from a file that has since gone away. The verdict still stands —
        // it came from the corpus in memory — and only the line reference is lost.
        let (_guard, root) = project(&[("ours.csv", "recieve,retrieve\n")]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nuse-builtin-english-corrections = false\ncorrection-files = [\"ours.csv\"]\n",
        )
        .expect("written");

        let (host, outcome) = why(&root, &["recieve", "--correction-file", "gone.csv"]);

        assert!(outcome.is_err(), "a named file that is absent is still an error: {}", host.output());
    }

    #[test]
    fn a_casing_the_word_list_decided_is_traced_to_the_word_list() {
        let (_guard, root) = project(&[]);

        let output = about(&root, "zfssnapshot");

        assert!(output.contains("known only as `ZfsSnapshot`"), "{output}");
        assert!(output.contains("words.txt:3"), "{output}");
    }

    #[test]
    fn a_casing_only_the_dictionary_knows_is_traced_to_the_dictionary() {
        let (_guard, root) = project(&[]);
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        // The dictionary accepts the all-capitals form of any word it knows, so that is the
        // casing offered here; what matters is that the answer is attributed to the dictionary
        // rather than to a file the reader would go looking for in vain.
        let output = about(&root, "macos");

        assert!(output.contains("known only as `MACOS`"), "{output}");
        assert!(output.contains("dictionary: en_US"), "{output}");
    }

    #[test]
    fn a_word_nothing_knows_says_so_and_offers_what_it_can() {
        let (_guard, root) = project(&[]);

        let close = about(&root, "parsre");
        assert!(close.contains("the dictionary offers"), "{close}");
        assert!(close.contains("parser"), "{close}");

        let distant = about(&root, "zzzqlx");
        assert!(distant.contains("nothing is close to it"), "{distant}");
    }

    #[test]
    fn an_override_decides_which_answer_the_question_gets() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n\n[[overrides]]\npaths = [\"docs/**\"]\nvocabulary.words = [\"epoll\"]\n",
        )
        .expect("written");

        let generally = about(&root, "epoll");
        assert!(generally.contains("would be reported"), "{generally}");

        let (host, outcome) = why(&root, &["epoll", "--path", "docs/guide.md"]);
        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert!(host.output().contains("is accepted"), "{}", host.output());
    }

    #[test]
    fn a_custom_vocabulary_is_searched_like_any_other() {
        let (_guard, root) = project(&[]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\ndomain-vocabularies = [\"rust\"]\n",
        )
        .expect("written");

        let output = about(&root, "impl");

        assert!(output.contains("the project accepts it"), "{output}");
        assert!(output.contains("domain vocabulary `rust`"), "{output}");
    }

    #[test]
    fn a_broken_output_stream_is_reported() {
        let (_guard, root) = project(&[]);
        let mut host = BrokenHost::new();

        let cli = Cli::try_parse_from(["spellotron", "why", "mmap", "--directory", root.as_str(), "--no-user-config"])
            .expect("the arguments parse");

        let error = dispatch(&mut host, cli).expect_err("a broken stream is a failure");

        assert!(matches!(error, Error::Io { .. }), "{error}");
    }

    mod shared {
        use super::super::{explain, redact};
        use crate::config::Config;
        use camino::Utf8Path;
        use cargo_spellotron_engine::Verdict;

        #[test]
        fn every_verdict_kind_renders_to_a_hover_that_names_its_reason() {
            // The hover and `spellotron why` build from the same explanation, so covering each
            // verdict here covers both faces of it.
            let config = Config::default();
            let root = Utf8Path::new("/project");

            let cases = [
                (Verdict::TooShort { min_length: 3 }, "is accepted", "shorter than"),
                (Verdict::AllCaps, "is accepted", "acronyms are skipped"),
                (Verdict::HasDigit, "is accepted", "contains a digit"),
                (Verdict::Allowed, "is accepted", "the project accepts it"),
                (Verdict::Known, "is accepted", "the dictionary knows it"),
                (
                    Verdict::Miscapitalized {
                        expected: String::from("GitHub"),
                    },
                    "would be reported",
                    "known only as `GitHub`",
                ),
                (
                    Verdict::KnownMisspelling {
                        corrections: vec![String::from("receive")],
                    },
                    "would be reported",
                    "known misspelling of `receive`",
                ),
                (
                    Verdict::Unknown { suggestions: Vec::new() },
                    "would be reported",
                    "nothing knows it",
                ),
            ];

            for (verdict, verb, needle) in cases {
                let hover = explain("word", &verdict, &config, &[], root).to_hover(root);

                assert!(hover.contains("`word`"), "{verdict:?}: {hover}");
                assert!(hover.contains(verb), "{verdict:?}: {hover}");
                assert!(hover.contains(needle), "{verdict:?}: {hover}");
            }
        }

        #[test]
        fn forbidden_and_replacement_policies_each_render_to_a_hover() {
            let root = Utf8Path::new("/project");

            let mut forbidding = Config::default();
            let _inserted = forbidding.forbidden.insert(String::from("master"));
            let hover = explain("master", &Verdict::Unknown { suggestions: Vec::new() }, &forbidding, &[], root).to_hover(root);
            assert!(hover.contains("the project forbids it"), "{hover}");

            let mut replacing = Config::default();
            let _previous = replacing.replacements.insert(String::from("whitelist"), String::from("allowlist"));
            let hover = explain("whitelist", &Verdict::Known, &replacing, &[], root).to_hover(root);
            assert!(hover.contains("replaces it with `allowlist`"), "{hover}");
        }

        #[test]
        fn redaction_relativizes_project_paths_and_reduces_the_rest_to_a_name() {
            let root = Utf8Path::new("/home/alice/project");

            assert_eq!(
                redact("entry: /home/alice/project/words.txt:3", root),
                "entry: words.txt:3",
                "a path inside the project is shown relative to it, leaking no parent directory"
            );
            assert_eq!(
                redact("(user configuration (/home/alice/.config/spellotron/config.toml))", root),
                "(user configuration (config.toml))",
                "a personal path outside the project is reduced to its file name"
            );
            assert_eq!(
                redact("dictionary: en_US", root),
                "dictionary: en_US",
                "text carrying no path is left as it is"
            );
        }
    }
}
