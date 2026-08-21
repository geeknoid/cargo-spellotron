use crate::IoOperation;
use crate::commands::layers_for;
use crate::commands::{CommonArgs, Outcome};
use crate::host::Host;
use crate::project_root::ProjectRoot;
use crate::sanitize;
use crate::{Error, catalog::Catalog, dictionary, install};
use camino::Utf8PathBuf;
use clap::{Args, Subcommand};
use core::fmt::Write as _;

/// The file recording which dictionaries `spellotron dict install` acquired.
const LOCK_FILE: &str = "spellotron-dictionaries.lock";

/// What `spellotron dict` was asked to do.
#[derive(Debug, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "these are independent command line flags, not a state machine"
)]
pub(crate) struct DictArgs {
    #[command(subcommand)]
    command: Option<DictCommand>,

    /// Show every directory searched, whether or not it holds a dictionary.
    #[arg(long)]
    paths: bool,

    /// Report the dictionaries for this language instead of the configured ones. Repeatable.
    #[arg(long = "language", value_name = "LANGUAGE")]
    language: Vec<String>,

    /// An extra directory to search, exactly as `check --search-path` would. Repeatable.
    #[arg(long = "search-path", value_name = "DIR")]
    search_paths: Vec<Utf8PathBuf>,

    /// Report as if the embedded English dictionary were loaded.
    #[arg(long, conflicts_with = "no_builtin_english_dictionary")]
    use_builtin_english_dictionary: bool,

    /// Report as if the embedded English dictionary were not loaded.
    #[arg(long)]
    no_builtin_english_dictionary: bool,

    /// Report as if user and operating-system dictionaries were discovered automatically.
    #[arg(long)]
    use_system_dictionaries: bool,
}

/// The dictionary catalog actions.
#[derive(Debug, Subcommand)]
enum DictCommand {
    /// List the dictionaries that can be installed from the catalog.
    List,

    /// Install a cataloged dictionary from its pinned upstream.
    Install(InstallArgs),
}

/// What `spellotron dict install` was asked to do.
#[derive(Debug, Args)]
struct InstallArgs {
    /// The language to install, named as its Hunspell files are.
    #[arg(value_name = "LANGUAGE")]
    language: String,

    /// Install into the user's data directory rather than the project.
    #[arg(long, conflicts_with = "to")]
    user: bool,

    /// Install into this directory instead of the default `dictionaries` directory.
    #[arg(long, value_name = "DIR")]
    to: Option<Utf8PathBuf>,

    /// Do not use the network: verify an already-installed dictionary instead of downloading.
    #[arg(long)]
    offline: bool,
}

/// Runs `spellotron dict` and its subcommands.
///
/// # Errors
///
/// Fails if the configuration cannot be resolved, a dictionary cannot be installed, or the host's
/// output stream does.
pub(crate) fn run(host: &mut dyn Host, args: &DictArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    match &args.command {
        None => report(host, args, common),
        Some(DictCommand::List) => list(host),
        Some(DictCommand::Install(install)) => acquire(host, install, common, &install::NetworkFetcher::new()),
    }
}

/// Lists the catalog, so a user can see what `install` can acquire and under what license.
fn list(host: &mut dyn Host) -> Result<Outcome, Error> {
    let catalog = Catalog::bundled()?;

    let mut text = String::new();
    text.push_str("installable dictionaries:\n\n");
    for entry in catalog.entries() {
        let _ignored = writeln!(text, "  {}  {}", entry.language, entry.description);
        let _ignored = writeln!(text, "    license: {} <{}>", entry.license, entry.license_url);
        let _ignored = writeln!(text, "    source:  {} ({})", entry.source, entry.revision);
    }
    text.push_str("\ninstall one with `spellotron dict install <language>`.\n");

    write_out(host, &text)?;

    Ok(Outcome::Success)
}

/// Installs one cataloged dictionary, downloading through `fetcher` unless offline.
fn acquire(host: &mut dyn Host, args: &InstallArgs, common: &CommonArgs, fetcher: &dyn install::Fetcher) -> Result<Outcome, Error> {
    let (root, _layers) = layers_for(common)?;
    let catalog = Catalog::bundled()?;

    let entry = catalog.find(&args.language).ok_or_else(|| {
        let available: Vec<&str> = catalog.entries().iter().map(|entry| entry.language.as_str()).collect();
        Error::Setting {
            key: String::from("dictionary install"),
            detail: format!(
                "`{}` is not in the catalog; the available languages are {}",
                args.language,
                available.join(", ")
            ),
        }
    })?;

    let (directory, lock) = destination(args, &root);
    let report = install::install(entry, &directory, &lock, fetcher, args.offline)?;

    let mut text = String::new();
    let action = if report.aff == install::Acquisition::Downloaded || report.dic == install::Acquisition::Downloaded {
        "installed"
    } else {
        "verified"
    };
    let _ignored = writeln!(
        text,
        "{action} {} ({}) into {}",
        report.language, entry.description, report.directory
    );
    let _ignored = writeln!(
        text,
        "  license: {} <{}>  (spellotron does not redistribute it)",
        entry.license, entry.license_url
    );
    let _ignored = writeln!(text, "  locked:  {}", report.lock);
    if args.user {
        text.push_str("\nrun with `--use-system-dictionaries` (or set `dictionary.use-system-dictionaries`) to consult it.\n");
    } else {
        let _ignored = writeln!(
            text,
            "\nadd `search-paths = [\"{}\"]` under `[dictionary]` in spellotron.toml, then commit the\n\
             files and {LOCK_FILE} to check against it everywhere.",
            relative_to_root(&directory, &root)
        );
    }

    write_out(host, &text)?;

    Ok(Outcome::Success)
}

/// The directory to install into and the lock file to record it in.
fn destination(args: &InstallArgs, root: &Utf8PathBuf) -> (Utf8PathBuf, Utf8PathBuf) {
    if args.user {
        let base = dictionary::automatic_paths().into_iter().next();
        let directory = base.unwrap_or_else(|| root.join("dictionaries"));
        let lock = directory
            .parent()
            .map_or_else(|| directory.join(LOCK_FILE), |parent| parent.join(LOCK_FILE));

        return (directory, lock);
    }

    let directory = match &args.to {
        Some(path) if path.is_absolute() => path.clone(),
        Some(path) => root.join(path),
        None => root.join("dictionaries"),
    };

    (directory, root.join(LOCK_FILE))
}

/// A directory named relative to the project root when it is beneath it.
fn relative_to_root(directory: &Utf8PathBuf, root: &Utf8PathBuf) -> String {
    directory
        .strip_prefix(root)
        .map_or_else(|_error| directory.to_string(), ToString::to_string)
}

fn write_out(host: &mut dyn Host, text: &str) -> Result<(), Error> {
    write!(host.out(), "{text}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })
}

/// Reports which dictionaries are in use and where they came from.
///
/// "It says my dictionary is missing" is the single most common way a spell checker fails to start,
/// and answering it well means showing every source a run loads, in the order they are consulted,
/// per language. A word is accepted if any of them knows it, so a report that showed only the first
/// would make a user think the others were ignored.
///
/// # Errors
///
/// Fails if the configuration cannot be resolved, or if the host's output stream does.
fn report(host: &mut dyn Host, args: &DictArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    let (root, layers) = layers_for(common)?;
    let mut config = layers.resolve_in(&ProjectRoot::new(&root)?, None)?.config;

    // The same source controls a run takes, applied to the report so that `dict` previews exactly
    // what `check` would load rather than a differently configured guess.
    if !args.language.is_empty() {
        config.languages.clone_from(&args.language);
    }
    if args.use_builtin_english_dictionary {
        config.use_builtin_english_dictionary = true;
    } else if args.no_builtin_english_dictionary {
        config.use_builtin_english_dictionary = false;
    }
    if args.use_system_dictionaries {
        config.use_system_dictionaries = true;
    }

    let mut explicit: Vec<Utf8PathBuf> = config
        .search_paths
        .iter()
        .map(|path| if path.is_absolute() { path.clone() } else { root.join(path) })
        .collect();
    for path in &args.search_paths {
        explicit.push(if path.is_absolute() { path.clone() } else { root.join(path) });
    }

    let mut text = String::new();
    let mut missing = Vec::new();

    // Writing to a `String` cannot fail, so the results below are deliberately discarded rather
    // than threaded through this function's error type.
    let _ignored = writeln!(
        text,
        "language: {}",
        config
            .languages
            .iter()
            .map(|l| sanitize::present(l, false))
            .collect::<Vec<_>>()
            .join(", ")
    );

    for language in &config.languages {
        let _ignored = writeln!(text, "\n{}:", sanitize::present(language, false));

        let sources = dictionary::collect_sources(
            language,
            &explicit,
            config.use_builtin_english_dictionary,
            config.use_system_dictionaries,
        );

        if sources.is_empty() {
            text.push_str("  status:  not found\n");
            missing.push(language.clone());
            continue;
        }

        for source in &sources {
            let _ignored = writeln!(text, "  - {} [{}]", source.describe(), origin_label(source.origin()));
        }
    }

    if args.paths || !missing.is_empty() {
        text.push_str("\nsearch paths, in order:\n");

        for path in &explicit {
            let _ignored = writeln!(text, "  explicit:  {path}");
        }
        if explicit.is_empty() {
            text.push_str("  explicit:  none\n");
        }

        if config.use_system_dictionaries {
            for path in dictionary::automatic_paths() {
                let _ignored = writeln!(text, "  automatic: {path}");
            }
        } else {
            text.push_str("  automatic: disabled (set `dictionary.use-system-dictionaries` or pass `--use-system-dictionaries`)\n");
        }

        for language in &missing {
            let _ignored = writeln!(
                text,
                "\nput {language}.aff and {language}.dic in one of the explicit directories, or add one\n\
                 to `search-paths` under `[dictionary]` in spellotron.toml"
            );
        }
    }

    write!(host.out(), "{text}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })?;

    if missing.is_empty() {
        return Ok(Outcome::Success);
    }

    // A report saying the dictionary is missing is still a run that could not do what it was asked,
    // and a script that installs a dictionary when one is absent has only the exit status to go on.
    // The detail is deliberately short: the sources were listed above, and repeating them here
    // would print the same list twice in one run.
    Err(Error::Setting {
        key: String::from("dictionary.language"),
        detail: format!(
            "no dictionary was found for {}; the sources that were searched are listed above",
            missing.join(", ")
        ),
    })
}

/// The label `dict` prints for a source's origin.
const fn origin_label(origin: dictionary::Origin) -> &'static str {
    match origin {
        dictionary::Origin::Explicit => "explicit",
        dictionary::Origin::Embedded => "bundled",
        dictionary::Origin::Automatic => "automatic",
    }
}

#[cfg(test)]
mod tests {
    use crate::Error;
    use crate::commands::{Cli, EXIT_FAILURE, Outcome, dispatch};
    use crate::host::{BrokenHost, BufferHost};
    use camino::Utf8PathBuf;
    use clap::Parser as _;
    use std::fs;
    use std::io::ErrorKind;
    use std::process::ExitCode;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "1\nthe\n";

    fn temp() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        (guard, root)
    }

    fn command(args: &[&str]) -> BufferHost {
        let (host, outcome) = attempt(args);

        assert_eq!(outcome.expect("reporting cannot fail"), Outcome::Success);

        host
    }

    /// Runs the command and hands back both what it printed and what it came to.
    fn attempt(args: &[&str]) -> (BufferHost, Result<Outcome, Error>) {
        let mut all = vec!["spellotron"];
        all.extend_from_slice(args);
        all.push("--no-user-config");

        let cli = Cli::try_parse_from(&all).expect("the arguments parse");
        let mut host = BufferHost::new();
        let outcome = dispatch(&mut host, cli);

        (host, outcome)
    }

    #[test]
    fn the_catalog_is_listed_with_its_licenses() {
        let host = command(&["dict", "list"]);

        let output = host.output();
        assert!(output.contains("installable dictionaries"), "{output}");
        for language in ["en_US", "en_GB", "de_DE", "fr_FR", "es_ES"] {
            assert!(output.contains(language), "the catalog must list {language}: {output}");
        }
        assert!(output.contains("license:"), "{output}");
        assert!(output.contains("wooorm/dictionaries"), "{output}");
    }

    #[test]
    fn installing_a_language_that_is_not_in_the_catalog_names_the_ones_that_are() {
        let (_guard, root) = temp();

        let (_host, outcome) = attempt(&["dict", "install", "xx_YY", "--directory", root.as_str()]);
        let error = outcome.expect_err("an uncataloged language is a failure");

        assert!(
            matches!(&error, Error::Setting { key, detail } if key == "dictionary install" && detail.contains("en_US")),
            "{error}"
        );
    }

    #[test]
    fn an_offline_install_of_a_dictionary_that_is_not_present_fails_without_the_network() {
        // Offline, `install` never reaches the network — it verifies what is already there — so a
        // missing dictionary is a plain file error rather than a download attempt.
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"de_DE\"\n").expect("written");

        let (_host, outcome) = attempt(&["dict", "install", "de_DE", "--offline", "--directory", root.as_str()]);
        let error = outcome.expect_err("offline with nothing installed is a failure");

        assert!(matches!(error, Error::Io { .. }), "{error}");
    }

    #[test]
    fn a_dictionary_that_is_present_is_reported_with_its_files() {
        let (_guard, root) = temp();
        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        let host = command(&["dict", "--directory", root.as_str()]);

        let output = host.output();
        assert!(output.contains("language: en_US"), "{output}");
        assert!(output.contains("en_US.aff"), "{output}");
        assert!(output.contains("en_US.dic"), "{output}");
    }

    #[test]
    fn a_missing_dictionary_lists_the_search_paths_that_were_tried() {
        // Without this, "dictionary not found" is a dead end: the user has nowhere to put the file.
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let (host, _outcome) = attempt(&["dict", "--directory", root.as_str()]);

        let output = host.output();
        assert!(output.contains("not found"), "{output}");
        assert!(output.contains("search paths, in order"), "{output}");
        assert!(output.contains("automatic: disabled"), "{output}");
        assert!(output.contains("put xx_YY.aff"), "{output}");
    }

    #[test]
    fn the_bundled_dictionary_is_labeled_and_system_discovery_is_reported_as_disabled() {
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"en_US\"\n").expect("written");

        let host = command(&["dict", "--directory", root.as_str(), "--paths"]);

        let output = host.output();
        assert!(output.contains("bundled (embedded) [bundled]"), "{output}");
        assert!(output.contains("automatic: disabled"), "{output}");
    }

    #[test]
    fn opting_into_system_discovery_lists_the_automatic_directories() {
        let (_guard, root) = temp();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"en_US\"\nuse-system-dictionaries = true\n",
        )
        .expect("written");

        let host = command(&["dict", "--directory", root.as_str(), "--paths"]);

        let output = host.output();
        assert!(output.contains("automatic: "), "{output}");
        assert!(output.contains("hunspell"), "{output}");
    }

    #[test]
    fn a_missing_dictionary_says_what_to_do_about_it() {
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let (host, _outcome) = attempt(&["dict", "--directory", root.as_str()]);

        assert!(host.output().contains("search-paths"), "{}", host.output());
    }

    #[test]
    fn a_run_that_finds_no_dictionary_fails_rather_than_reporting_success() {
        // The report is the answer to the question asked, but the run still could not do the job,
        // and a script that installs a dictionary when one is absent has only the status to go on.
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let (_host, outcome) = attempt(&["dict", "--directory", root.as_str()]);
        let error = outcome.expect_err("a missing dictionary is a failure");

        assert!(
            matches!(&error, Error::Setting { key, detail }
                if key == "dictionary.language" && detail.contains("xx_YY")),
            "{error:?}"
        );
    }

    #[test]
    fn a_missing_dictionary_leaves_the_shell_the_status_the_documentation_promises() {
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let mut host = BufferHost::new();
        let code = crate::commands::main(
            &mut host,
            ["spellotron", "dict", "--directory", root.as_str(), "--no-user-config"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );

        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(EXIT_FAILURE)));
        assert!(host.output().contains("not found"), "{}", host.output());
    }

    #[test]
    fn the_search_path_is_shown_on_request_even_when_a_dictionary_was_found() {
        let (_guard, root) = temp();
        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        let host = command(&["dict", "--directory", root.as_str(), "--paths"]);

        assert!(host.output().contains("search paths, in order"), "{}", host.output());
    }

    #[test]
    fn every_loaded_source_is_listed_with_its_origin() {
        let (_guard, root) = temp();
        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        let host = command(&["dict", "--directory", root.as_str()]);

        let output = host.output();
        // The explicit pair the project pinned, and the bundled dictionary it unions with.
        let explicit = output.lines().find(|line| line.contains("[explicit]")).expect("an explicit source");
        assert!(explicit.contains(root.as_str()), "{explicit}");
        assert!(output.contains("bundled (embedded) [bundled]"), "{output}");
    }

    #[test]
    fn a_report_that_cannot_be_written_is_an_error_naming_the_output_stream() {
        // `spellotron dict | head` closes the pipe, and a report nobody can read is a failure to
        // say so rather than a success.
        let (_guard, root) = temp();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        let cli =
            Cli::try_parse_from(["spellotron", "dict", "--directory", root.as_str(), "--no-user-config"]).expect("the arguments parse");
        let mut host = BrokenHost::new();

        let error = dispatch(&mut host, cli).expect_err("a closed output stream is a failure");

        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );
    }
}
