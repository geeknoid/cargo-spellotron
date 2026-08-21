use super::Filter;
use crate::Error;
use crate::IoOperation;
use crate::config::Config;
use crate::host::Host;
use crate::sanitize;
use camino::{Utf8Path, Utf8PathBuf};
use ignore::WalkBuilder;
use std::fs;
use std::sync::Mutex;

/// Collects the files to check under `roots`.
///
/// A root that names a file is taken at its word: asking for a file by name is an explicit
/// instruction, and silently declining to check it because it did not match a glob would be
/// baffling. Only the files found by walking a directory are filtered, and they are filtered by
/// their path relative to `base`, which is the project root the configuration file's globs are
/// written against.
///
/// A directory entry that cannot be read is reported on the host's error stream and the walk
/// carries on, for the same reason an unreadable file does not end a run: a repository will
/// contain a directory this user cannot open, and losing the other nine hundred files over it
/// would make the tool unusable in exactly the setting it is meant for. A root that cannot be
/// opened at all is different — that is the instruction itself failing — and stays an error.
///
/// # Errors
///
/// Fails if a root cannot be opened.
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) fn collect(
    host: &mut dyn Host,
    roots: &[Utf8PathBuf],
    base: &Utf8Path,
    config: &Config,
    filter: &Filter,
) -> Result<Vec<Utf8PathBuf>, Error> {
    let mut found = Vec::new();

    for root in roots {
        let metadata = match fs::metadata(root) {
            Ok(metadata) => metadata,
            Err(source) => {
                return Err(Error::Io {
                    operation: IoOperation::Read,
                    path: root.clone(),
                    source,
                });
            }
        };

        if metadata.is_file() {
            found.push(root.clone());
            continue;
        }

        walk(host, root, base, config, filter, &mut found);
    }

    // The walk visits directory entries in whatever order the file system reports them, which is
    // not stable across machines. Sorting makes a run's output — and so its diff in CI — the same
    // everywhere.
    found.sort_unstable();
    found.dedup();

    Ok(found)
}

/// Walks one directory in parallel, adding the files the filter admits.
///
/// Uses the `ignore` crate's parallel walker so that large trees with many directories benefit
/// from concurrent readdir.  Warnings about unreadable entries are collected and flushed to the
/// host's error stream after the walk, because the host is not thread-safe.
fn walk(host: &mut dyn Host, root: &Utf8Path, base: &Utf8Path, config: &Config, filter: &Filter, found: &mut Vec<Utf8PathBuf>) {
    let mut builder = WalkBuilder::new(root);

    _ = builder
        .hidden(!config.visit_hidden)
        .parents(config.respect_gitignore)
        .git_ignore(config.respect_gitignore)
        .git_global(config.respect_gitignore)
        .git_exclude(config.respect_gitignore)
        .ignore(config.respect_gitignore)
        .require_git(false);

    let collected: Mutex<Vec<Utf8PathBuf>> = Mutex::new(Vec::new());
    let warnings: Mutex<Vec<String>> = Mutex::new(Vec::new());

    builder.build_parallel().run(|| {
        let collected = &collected;
        let warnings = &warnings;

        Box::new(move |entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let msg = format!(
                        "spellotron: skipping an entry under {}: {error}",
                        sanitize::present(root.as_str(), false)
                    );
                    warnings.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(msg);
                    return ignore::WalkState::Continue;
                }
            };

            #[expect(clippy::filetype_is_file, reason = "only regular files are checked, not every non-directory")]
            if !entry.file_type().is_some_and(|kind| kind.is_file() && !kind.is_symlink()) {
                return ignore::WalkState::Continue;
            }

            let Ok(path) = Utf8PathBuf::from_path_buf(entry.into_path()) else {
                return ignore::WalkState::Continue;
            };

            if filter.admits(path.strip_prefix(base).unwrap_or(&path)) {
                collected.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(path);
            }

            ignore::WalkState::Continue
        })
    });

    found.extend(collected.into_inner().unwrap_or_default());

    for warning in warnings.into_inner().unwrap_or_default() {
        let _ignored = writeln!(host.err(), "{warning}");
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
#[cfg(test)]
pub(super) fn walk_entries(
    host: &mut dyn Host,
    root: &Utf8Path,
    base: &Utf8Path,
    filter: &Filter,
    found: &mut Vec<Utf8PathBuf>,
    entries: impl IntoIterator<Item = Result<ignore::DirEntry, ignore::Error>>,
) {
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                // Writing the warning is best effort: a run whose error stream has gone away has
                // bigger problems than a directory it could not open, and neither is a reason to
                // stop looking at the files it can read.
                let _ignored = writeln!(
                    host.err(),
                    "spellotron: skipping an entry under {}: {error}",
                    sanitize::present(root.as_str(), false)
                );
                continue;
            }
        };

        // Directories, symlinks, sockets, and devices are all skipped: only a regular file has
        // text worth checking, and "not a directory" is not the same test.
        #[expect(clippy::filetype_is_file, reason = "only regular files are checked, not every non-directory")]
        if !entry.file_type().is_some_and(|kind| kind.is_file() && !kind.is_symlink()) {
            continue;
        }

        // A path that is not UTF-8 cannot be a path this tool reports, since every message it
        // prints is text. Skipping is better than failing the whole run over a file that was
        // almost certainly not going to be checked anyway.
        let Ok(path) = Utf8PathBuf::from_path_buf(entry.into_path()) else {
            continue;
        };

        if filter.admits(path.strip_prefix(base).unwrap_or(&path)) {
            found.push(path);
        }
    }
}
