//! Where a command's configuration comes from, and the directory it is resolved against.

use super::cli::CommonArgs;
use crate::Error;
use crate::config::{self, Layers, Source};
use camino::{Utf8Path, Utf8PathBuf};
use std::env;

/// The directory configuration is resolved against, and the layers found there.
///
/// Every command that reads configuration goes through here, so that `--config`, `--directory`,
/// and `--no-user-config` mean the same thing everywhere. A flag that works on one subcommand and
/// is quietly ignored on another is the kind of inconsistency that makes a tool feel unreliable.
///
/// # Errors
///
/// Fails if a configuration file named on the command line does not exist, or if any file that is
/// found cannot be read or understood.
pub fn layers_for(common: &CommonArgs) -> Result<(Utf8PathBuf, Layers), Error> {
    let directory = match &common.directory {
        Some(directory) => directory.clone(),
        None => current_directory()?,
    };

    let mut layers = Layers::new();

    if !common.no_user_config {
        if let Some((source, raw)) = config::user_words_layer() {
            layers.push(source, raw);
        }

        if let Some(path) = config::user_file() {
            layers.push(Source::User(path.clone()), config::read(&path)?);
        }
    }

    // Settings written in a Cargo manifest sit between the user's opinions and the project's own
    // file, and are found the same way from wherever the tool was invoked.
    for (path, raw) in config::manifest_layers(&directory)? {
        layers.push(Source::Manifest(path), raw);
    }

    // A file named explicitly is used whether or not the walk upwards would have found it, and its
    // directory becomes the project root. So does the directory of a file the walk upwards found:
    // the globs in `files.include`, `files.exclude`, and an `[[overrides]]` block are written
    // against the project, so anchoring them to the directory the tool happened to be invoked from
    // would make them mean something different in every subdirectory. Only when there is no
    // project file at all — nothing to be relative to — does the working directory stand in.
    let (root, project) = common.config.as_ref().map_or_else(
        || {
            let found = config::find_project_file(&directory);
            let root = found
                .as_deref()
                .and_then(Utf8Path::parent)
                .map_or_else(|| directory.clone(), Utf8Path::to_path_buf);

            (root, found)
        },
        |path| (path.parent().map_or_else(current_path, Utf8Path::to_path_buf), Some(path.clone())),
    );

    if let Some(path) = project {
        layers.push(Source::Project(path.clone()), config::read(&path)?);
    }

    Ok((root, layers))
}

/// The directory the tool was run from.
fn current_directory() -> Result<Utf8PathBuf, Error> {
    let directory = env::current_dir().map_err(|source| Error::Io {
        operation: crate::IoOperation::Read,
        path: Utf8PathBuf::from("."),
        source,
    })?;

    Utf8PathBuf::from_path_buf(directory).map_err(|path| Error::Config {
        path: Utf8PathBuf::from("."),
        detail: format!("the working directory {} is not valid UTF-8", path.display()),
    })
}

fn current_path() -> Utf8PathBuf {
    Utf8PathBuf::from(".")
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::current_directory;
    use super::{current_path, layers_for};
    use crate::Error;
    use crate::commands::cli::CommonArgs;
    use crate::config::Source;
    use crate::config::harness::{in_a_home_of_its_own, temp};
    use camino::Utf8PathBuf;
    #[cfg(unix)]
    use std::env;
    use std::fs;
    #[cfg(unix)]
    use tempfile::TempDir;

    /// Tells a child process that it is the one that should do the work rather than spawn again.
    #[cfg(unix)]
    const CHILD: &str = "SPELLTRON_TEST_CHILD";

    /// Runs the named test again in a child process, with the given home directory.
    ///
    /// The working directory and the environment belong to the whole process, so a test that
    /// changes either would reach into every other test running beside it. A child process has its
    /// own of both, and its coverage counts towards the same run.
    #[cfg(unix)]
    fn in_a_child(name: &str) {
        use std::process::Command;

        let mut command = Command::new(env::current_exe().expect("the test binary"));
        let _ignored = command.args(["--exact", "--nocapture", name]).env_remove(CHILD).env(CHILD, name);

        let output = command.output().expect("the child runs");
        let report = String::from_utf8_lossy(&output.stdout).into_owned();
        let complaints = String::from_utf8_lossy(&output.stderr).into_owned();

        assert!(output.status.success(), "the child failed:\n{report}{complaints}");
        assert!(report.contains("1 passed"), "the child ran the test:\n{report}");
    }

    /// Whether this process is the child that should do the work.
    #[cfg(unix)]
    fn is_the_child(name: &str) -> bool {
        env::var_os(CHILD).is_some_and(|marker| marker == name)
    }

    #[test]
    fn the_users_own_configuration_file_is_one_of_the_layers() {
        // The user's file applies to every project they work on, so a project without one of its
        // own still has to be configured by it.
        if in_a_home_of_its_own("commands::layers::tests::the_users_own_configuration_file_is_one_of_the_layers") {
            return;
        }

        let directory = dirs::config_dir().expect("a configuration directory").join("spellotron");
        fs::create_dir_all(&directory).expect("created");
        fs::write(directory.join("spellotron.toml"), "[options]\nmin-length = 11\n").expect("written");

        let (_project, root) = temp();
        let common = CommonArgs {
            config: None,
            directory: Some(root),
            no_user_config: false,
            color: crate::commands::ColorMode::Auto,
        };

        let (_root, layers) = layers_for(&common).expect("the layers resolve");

        assert!(
            matches!(layers.entries().first(), Some(&(Source::User(_), _))),
            "the user's file is a layer"
        );
        assert_eq!(layers.resolve(None).expect("the settings resolve").config.min_length, 11);
    }

    #[test]
    fn settings_in_a_cargo_manifest_are_one_of_the_layers() {
        // A Rust project has a manifest whether or not it has a `spellotron.toml`, and settings
        // written there have to reach a run started from the command line, not only one whose
        // layers were built by the library.
        let (_project, root) = temp();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"thing\"\n\n[package.metadata.spellotron]\noptions.min-length = 12\n",
        )
        .expect("written");

        let common = CommonArgs {
            config: None,
            directory: Some(root.clone()),
            no_user_config: true,
            color: crate::commands::ColorMode::Auto,
        };

        let (_root, layers) = layers_for(&common).expect("the layers resolve");

        let sources: Vec<Source> = layers.entries().iter().map(|(source, _)| source.clone()).collect();

        assert_eq!(sources, [Source::Manifest(root.join("Cargo.toml"))]);
        assert_eq!(layers.resolve(None).expect("the settings resolve").config.min_length, 12);
    }

    #[cfg(unix)]
    #[test]
    fn a_working_directory_that_is_no_longer_there_is_reported_rather_than_guessed_at() {
        // A directory removed under a running process is what `git clean` or a rebuilt worktree
        // does, and the tool has to say so rather than pretend it was run somewhere else.
        const TEST: &str = "commands::layers::tests::a_working_directory_that_is_no_longer_there_is_reported_rather_than_guessed_at";
        if !is_the_child(TEST) {
            in_a_child(TEST);

            return;
        }

        let guard = TempDir::new().expect("a temporary directory");
        let gone = guard.path().join("gone");
        fs::create_dir(&gone).expect("created");
        env::set_current_dir(&gone).expect("moved into it");
        fs::remove_dir(&gone).expect("removed");

        let error = current_directory().expect_err("there is no working directory any more");

        assert!(matches!(&error, Error::Io { path, .. } if path == "."), "{error:?}");

        let common = CommonArgs {
            config: None,
            directory: None,
            no_user_config: true,
            color: crate::commands::ColorMode::Auto,
        };
        let _error = layers_for(&common).expect_err("there is still no working directory");
    }

    #[test]
    fn a_named_config_without_a_directory_uses_the_current_directory_as_root() {
        let common = CommonArgs {
            config: Some(Utf8PathBuf::from("missing-spellotron.toml")),
            directory: Some(Utf8PathBuf::from(".")),
            no_user_config: true,
            color: crate::commands::ColorMode::Auto,
        };

        let error = layers_for(&common).expect_err("the named file is absent");

        assert!(matches!(&error, Error::Io { path, .. } if path == "missing-spellotron.toml"));
        assert_eq!(current_path(), Utf8PathBuf::from("."));
    }

    #[cfg(unix)]
    #[test]
    fn a_working_directory_that_is_not_text_is_refused_with_an_explanation() {
        // Every message the tool prints is text, so a directory whose name is not says what is
        // wrong rather than failing later with a path nobody can read.
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        const TEST: &str = "commands::layers::tests::a_working_directory_that_is_not_text_is_refused_with_an_explanation";
        if !is_the_child(TEST) {
            in_a_child(TEST);

            return;
        }

        let guard = TempDir::new().expect("a temporary directory");
        let directory = guard.path().join(OsStr::from_bytes(&[0x64, 0x69, 0x72, 0xff]));
        fs::create_dir(&directory).expect("created");
        env::set_current_dir(&directory).expect("moved into it");

        let error = current_directory().expect_err("the working directory cannot be named");

        assert!(
            matches!(&error, Error::Config { path, detail } if path == "." && detail.contains("not valid UTF-8")),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_ambient_layer_marker_cannot_bypass_parent_orchestration() {
        use std::process::Command;

        let test = "commands::layers::tests::a_working_directory_that_is_not_text_is_refused_with_an_explanation";
        let output = Command::new(env::current_exe().expect("the test binary"))
            .args(["--exact", "--nocapture", test])
            .env(CHILD, "ambient")
            .output()
            .expect("the parent run starts");
        let report = String::from_utf8_lossy(&output.stdout);
        let complaints = String::from_utf8_lossy(&output.stderr);

        assert!(output.status.success(), "the parent-and-child run failed:\n{report}{complaints}");
        assert!(report.contains("1 passed"), "the parent test did not run:\n{report}");
    }
}
