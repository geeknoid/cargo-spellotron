use crate::commands::{CommonArgs, Outcome, layers_for};
use crate::config;
use crate::host::Host;
use crate::install::{self, Acquisition};
use crate::vocabulary_catalog::Catalog;
use crate::{Error, IoOperation, vocabulary_install};
use camino::Utf8PathBuf;
use clap::{Args, Subcommand};
use core::fmt::Write as _;

const LOCK_FILE: &str = "spellotron-vocabularies.lock";

/// What `spellotron vocab` was asked to do.
#[derive(Debug, Args)]
pub(crate) struct VocabArgs {
    #[command(subcommand)]
    command: VocabCommand,
}

/// Vocabulary catalog actions.
#[derive(Debug, Subcommand)]
enum VocabCommand {
    /// List the plain word lists that can be installed from the catalog.
    List,

    /// Install a cataloged word list from its pinned upstream.
    Install(InstallArgs),
}

/// What `spellotron vocab install` was asked to do.
#[derive(Debug, Args)]
struct InstallArgs {
    /// The catalog ID of the vocabulary to install.
    #[arg(value_name = "ID")]
    id: String,

    /// Install beside the user's configuration rather than in the project.
    #[arg(long, conflicts_with = "to")]
    user: bool,

    /// Install into this directory instead of the default `vocabularies` directory.
    #[arg(long, value_name = "DIR")]
    to: Option<Utf8PathBuf>,

    /// Do not use the network: verify an already-installed vocabulary instead of downloading.
    #[arg(long)]
    offline: bool,
}

/// Runs `spellotron vocab`.
///
/// # Errors
///
/// Fails if the catalog is malformed, a vocabulary cannot be installed, or output fails.
pub(crate) fn run(host: &mut dyn Host, args: &VocabArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    match &args.command {
        VocabCommand::List => list(host),
        VocabCommand::Install(install) => acquire(host, install, common, &install::NetworkFetcher::new()),
    }
}

fn list(host: &mut dyn Host) -> Result<Outcome, Error> {
    let catalog = Catalog::bundled()?;
    let mut text = String::from("installable vocabularies:\n\n");

    for entry in catalog.entries() {
        let _ignored = writeln!(text, "  {}  {}", entry.id, entry.description);
        let _ignored = writeln!(text, "    license: {} <{}>", entry.license, entry.license_url);
        let _ignored = writeln!(text, "    source:  {} ({})", entry.source, entry.revision);
    }
    text.push_str(
        "\ninstall one with `spellotron vocab install <id>`.\n\
         Smaller built-in lists remain available through `vocabulary.domain-vocabularies`.\n",
    );
    write_out(host, &text)?;

    Ok(Outcome::Success)
}

fn acquire(host: &mut dyn Host, args: &InstallArgs, common: &CommonArgs, fetcher: &dyn install::Fetcher) -> Result<Outcome, Error> {
    let (root, _layers) = layers_for(common)?;
    let catalog = Catalog::bundled()?;
    let entry = catalog.find(&args.id).ok_or_else(|| {
        let available: Vec<&str> = catalog.entries().iter().map(|entry| entry.id.as_str()).collect();
        Error::Setting {
            key: String::from("vocabulary install"),
            detail: format!(
                "`{}` is not in the catalog; the available vocabularies are {}",
                args.id,
                available.join(", ")
            ),
        }
    })?;
    let (directory, lock) = destination(args, &root)?;
    let report = vocabulary_install::install(entry, &directory, &lock, fetcher, args.offline)?;

    let action = if report.acquisition == Acquisition::Downloaded {
        "installed"
    } else {
        "verified"
    };
    let mut text = String::new();
    let _ignored = writeln!(text, "{action} {} ({}) at {}", report.id, entry.description, report.path);
    let _ignored = writeln!(
        text,
        "  license: {} <{}>  (spellotron does not redistribute it)",
        entry.license, entry.license_url
    );
    let _ignored = writeln!(text, "  locked:  {}", report.lock);
    let configured_path = if args.user {
        report.path.to_string()
    } else {
        relative_to_root(&report.path, &root)
    };
    let configured = toml::Value::String(configured_path).to_string();
    let target = if args.user {
        "your user spellotron.toml"
    } else {
        "spellotron.toml"
    };
    let _ignored = writeln!(
        text,
        "\nadd `word-files = [{configured}]` under `[vocabulary]` in {target} to use it."
    );
    if !args.user {
        let _ignored = writeln!(text, "Commit the word list and {LOCK_FILE} to reproduce it everywhere.");
    }
    write_out(host, &text)?;

    Ok(Outcome::Success)
}

fn destination(args: &InstallArgs, root: &Utf8PathBuf) -> Result<(Utf8PathBuf, Utf8PathBuf), Error> {
    if args.user {
        let words = config::user_words_path().ok_or_else(|| Error::Setting {
            key: String::from("vocabulary install --user"),
            detail: String::from("the operating system does not provide a user configuration directory"),
        })?;
        let base = words.parent().expect("the conventional user word list has a parent");
        return Ok((base.join("vocabularies"), base.join(LOCK_FILE)));
    }

    let directory = match &args.to {
        Some(path) if path.is_absolute() => path.clone(),
        Some(path) => root.join(path),
        None => root.join("vocabularies"),
    };
    Ok((directory, root.join(LOCK_FILE)))
}

fn relative_to_root(path: &Utf8PathBuf, root: &Utf8PathBuf) -> String {
    path.strip_prefix(root).map_or_else(|_error| path.to_string(), ToString::to_string)
}

fn write_out(host: &mut dyn Host, text: &str) -> Result<(), Error> {
    write!(host.out(), "{text}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })
}

#[cfg(test)]
mod tests {
    use crate::commands::{Cli, Outcome, dispatch};
    use crate::host::BufferHost;
    use camino::Utf8PathBuf;
    use clap::Parser as _;
    use tempfile::TempDir;

    fn temp() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        (guard, root)
    }

    fn attempt(args: &[&str]) -> (BufferHost, Result<Outcome, crate::Error>) {
        let mut all = vec!["spellotron"];
        all.extend_from_slice(args);
        all.push("--no-user-config");
        let cli = Cli::try_parse_from(&all).expect("the arguments parse");
        let mut host = BufferHost::new();
        let outcome = dispatch(&mut host, cli);
        (host, outcome)
    }

    #[test]
    fn the_catalog_is_listed_with_provenance_and_builtin_guidance() {
        let (host, outcome) = attempt(&["vocab", "list"]);
        assert_eq!(outcome.expect("listed"), Outcome::Success);

        let output = host.output();
        for id in ["companies", "computing-acronyms", "rust-crates", "software-tools"] {
            assert!(output.contains(id), "the catalog must list {id}: {output}");
        }
        assert!(output.contains("license: MIT"), "{output}");
        assert!(output.contains("domain-vocabularies"), "{output}");
    }

    #[test]
    fn an_unknown_id_names_the_available_vocabularies() {
        let (_guard, root) = temp();
        let (_host, outcome) = attempt(&["vocab", "install", "unknown", "--directory", root.as_str()]);
        let error = outcome.expect_err("an uncataloged vocabulary is a failure");

        assert!(error.to_string().contains("rust-crates"), "{error}");
    }

    #[test]
    fn offline_install_requires_the_cataloged_file_to_exist() {
        let (_guard, root) = temp();
        let (_host, outcome) = attempt(&["vocab", "install", "rust-crates", "--offline", "--directory", root.as_str()]);

        assert!(outcome.is_err(), "offline must not download a missing list");
    }
}
