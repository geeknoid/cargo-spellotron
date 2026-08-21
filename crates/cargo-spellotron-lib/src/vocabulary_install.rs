//! Installing a cataloged plain-text vocabulary.

use crate::install::{self, Acquisition, Fetcher};
use crate::vocabulary_catalog::CatalogEntry;
use crate::{Error, IoOperation, persist};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::WordList;
use serde::{Deserialize, Serialize};

/// The outcome of installing one vocabulary.
#[derive(Debug, Clone)]
pub(crate) struct Report {
    pub(crate) id: String,
    pub(crate) path: Utf8PathBuf,
    pub(crate) acquisition: Acquisition,
    pub(crate) lock: Utf8PathBuf,
}

/// Installs and validates `entry`, then records it in `lock_path`.
///
/// # Errors
///
/// Fails if the artifact cannot be fetched, does not match the catalog, is not UTF-8 in
/// Spellotron's one-entry-per-line format, or cannot be written.
pub(crate) fn install(
    entry: &CatalogEntry,
    directory: &Utf8Path,
    lock_path: &Utf8Path,
    fetcher: &dyn Fetcher,
    offline: bool,
) -> Result<Report, Error> {
    let path = directory.join(format!("{}.words", entry.id));
    let acquisition = install::acquire_validated(&entry.artifact, &path, fetcher, offline, |bytes| validate(entry, bytes))?;

    let mut lock = Lock::read(lock_path)?;
    lock.upsert(entry, &path, lock_path);
    lock.write(lock_path)?;

    Ok(Report {
        id: entry.id.clone(),
        path,
        acquisition,
        lock: lock_path.to_owned(),
    })
}

fn validate(entry: &CatalogEntry, bytes: &[u8]) -> Result<(), Error> {
    let text = core::str::from_utf8(bytes).map_err(|error| Error::Setting {
        key: String::from("vocabulary install"),
        detail: format!("`{}` is not UTF-8: {error}", entry.id),
    })?;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if has_cspell_operator(line) {
            return Err(Error::Setting {
                key: String::from("vocabulary install"),
                detail: format!(
                    "`{}` uses unsupported CSpell word-list syntax on line {}; cataloged vocabularies must contain plain entries",
                    entry.id,
                    index + 1
                ),
            });
        }
    }
    let mut words = WordList::new();
    words.extend_from_text(text).map_err(|error| Error::Setting {
        key: String::from("vocabulary install"),
        detail: format!("`{}` is not a plain one-entry-per-line word list: {error}", entry.id),
    })?;

    if words.is_empty() {
        return Err(Error::Setting {
            key: String::from("vocabulary install"),
            detail: format!("`{}` contains no vocabulary entries", entry.id),
        });
    }

    Ok(())
}

fn has_cspell_operator(line: &str) -> bool {
    line.starts_with(['!', '~', '+', '*', '=', ':']) || line.ends_with('*') || (line.ends_with('+') && !line.ends_with("++"))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Lock {
    #[serde(default, rename = "vocabulary")]
    vocabularies: Vec<LockEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct LockEntry {
    id: String,
    revision: String,
    source: String,
    license: String,
    license_url: String,
    file: String,
    url: String,
    sha256: String,
    bytes: u64,
}

impl Lock {
    fn read(path: &Utf8Path) -> Result<Self, Error> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(Error::Io {
                    operation: IoOperation::Read,
                    path: path.to_owned(),
                    source,
                });
            }
        };

        toml::from_str(&text).map_err(|error| Error::Config {
            path: path.to_owned(),
            detail: error.to_string(),
        })
    }

    fn upsert(&mut self, entry: &CatalogEntry, file: &Utf8Path, lock_path: &Utf8Path) {
        let recorded = lock_path
            .parent()
            .and_then(|base| file.strip_prefix(base).ok())
            .map_or_else(|| file.to_string(), ToString::to_string);
        let record = LockEntry {
            id: entry.id.clone(),
            revision: entry.revision.clone(),
            source: entry.source.clone(),
            license: entry.license.clone(),
            license_url: entry.license_url.clone(),
            file: if recorded.is_empty() { String::from(".") } else { recorded },
            url: entry.artifact.url.clone(),
            sha256: install::hex(&entry.artifact.sha256),
            bytes: entry.artifact.bytes,
        };

        self.vocabularies.retain(|held| held.id != entry.id);
        self.vocabularies.push(record);
        self.vocabularies.sort_by(|left, right| left.id.cmp(&right.id));
    }

    fn write(&self, path: &Utf8Path) -> Result<(), Error> {
        let body = toml::to_string(self).map_err(|error| Error::Setting {
            key: String::from("vocabulary lock"),
            detail: error.to_string(),
        })?;
        let text = format!("{LOCK_HEADER}{body}");

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                operation: IoOperation::Write,
                path: parent.to_owned(),
                source,
            })?;
        }
        persist::replace(path, text.as_bytes()).map_err(|source| Error::Io {
            operation: IoOperation::Replace,
            path: path.to_owned(),
            source,
        })
    }
}

const LOCK_HEADER: &str = "# spellotron vocabulary lock - generated by `spellotron vocab install`.\n\
    # Commit this file with the word lists it records to reproduce them on another machine.\n\
    # Each vocabulary remains under the license linked here; spellotron does not redistribute it.\n\n";

#[cfg(test)]
mod tests {
    use super::install;
    use crate::Error;
    use crate::catalog::Artifact;
    use crate::install::{Acquisition, Fetcher};
    use crate::vocabulary_catalog::CatalogEntry;
    use camino::Utf8PathBuf;
    use core::cell::RefCell;
    use sha2::{Digest as _, Sha256};
    use tempfile::TempDir;

    const WORDS: &[u8] = b"# test\nserde\nGitHub\n";

    struct FakeFetcher {
        bytes: Vec<u8>,
        requests: RefCell<usize>,
    }

    impl FakeFetcher {
        fn new(bytes: &[u8]) -> Self {
            Self {
                bytes: bytes.to_vec(),
                requests: RefCell::new(0),
            }
        }
    }

    impl Fetcher for FakeFetcher {
        fn fetch(&self, _url: &str, _limit: u64) -> Result<Vec<u8>, Error> {
            *self.requests.borrow_mut() += 1;
            Ok(self.bytes.clone())
        }
    }

    fn temp() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        (guard, root)
    }

    fn entry(id: &str, words: &[u8]) -> CatalogEntry {
        CatalogEntry {
            id: id.to_owned(),
            description: String::from("Test words"),
            revision: String::from("source@abc"),
            source: String::from("https://example.test/source"),
            license: String::from("MIT"),
            license_url: String::from("https://example.test/license"),
            artifact: Artifact {
                url: String::from("https://example.test/words"),
                sha256: Sha256::digest(words).into(),
                bytes: words.len() as u64,
            },
        }
    }

    #[test]
    fn installs_write_a_sorted_reproducible_lock() {
        let (_guard, root) = temp();
        let fetcher = FakeFetcher::new(WORDS);
        let report = install(
            &entry("rust-crates", WORDS),
            &root.join("vocabularies"),
            &root.join("spellotron-vocabularies.lock"),
            &fetcher,
            false,
        )
        .expect("installed");

        assert_eq!(report.acquisition, Acquisition::Downloaded);
        assert_eq!(std::fs::read(&report.path).expect("read"), WORDS);
        let _report = install(
            &entry("companies", WORDS),
            &root.join("vocabularies"),
            &root.join("spellotron-vocabularies.lock"),
            &fetcher,
            false,
        )
        .expect("second vocabulary installed");
        let lock = std::fs::read_to_string(&report.lock).expect("lock");
        assert!(lock.contains("id = \"rust-crates\""), "{lock}");
        assert!(lock.contains("file = \"vocabularies/rust-crates.words\""), "{lock}");
        assert!(
            lock.find("id = \"companies\"") < lock.find("id = \"rust-crates\""),
            "entries must be sorted by ID: {lock}"
        );
    }

    #[test]
    fn invalid_word_list_bytes_never_replace_the_destination() {
        let (_guard, root) = temp();
        let invalid = b"two words\n";
        let path = root.join("vocabularies/bad.words");
        let error = install(
            &entry("bad", invalid),
            &root.join("vocabularies"),
            &root.join("spellotron-vocabularies.lock"),
            &FakeFetcher::new(invalid),
            false,
        )
        .expect_err("whitespace makes an entry unusable");

        assert!(error.to_string().contains("one-entry-per-line"), "{error}");
        assert!(!path.exists(), "invalid bytes must not be persisted");
    }

    #[test]
    fn cspell_word_list_operators_are_not_misread_as_plain_words() {
        let (_guard, root) = temp();
        let invalid = b"!forbidden\n";
        let error = install(
            &entry("bad", invalid),
            &root.join("vocabularies"),
            &root.join("spellotron-vocabularies.lock"),
            &FakeFetcher::new(invalid),
            false,
        )
        .expect_err("CSpell operators are outside the catalog format");

        assert!(error.to_string().contains("unsupported CSpell word-list syntax"), "{error}");
        assert!(!root.join("vocabularies/bad.words").exists());
    }

    #[test]
    fn a_verified_existing_vocabulary_is_reused_without_fetching() {
        let (_guard, root) = temp();
        let directory = root.join("vocabularies");
        std::fs::create_dir_all(&directory).expect("directory");
        std::fs::write(directory.join("rust-crates.words"), WORDS).expect("words");
        let fetcher = FakeFetcher::new(b"must not be fetched");

        let report = install(
            &entry("rust-crates", WORDS),
            &directory,
            &root.join("spellotron-vocabularies.lock"),
            &fetcher,
            false,
        )
        .expect("verified");

        assert_eq!(report.acquisition, Acquisition::AlreadyPresent);
        assert_eq!(*fetcher.requests.borrow(), 0);
    }

    // --- T4: every cataloged word-list rejection class ---

    /// Each operator listed in `has_cspell_operator` must produce a rejection.
    #[test]
    fn every_cspell_leading_operator_is_rejected() {
        for prefix in ["!", "~", "+", "*", "=", ":"] {
            let word = format!("{prefix}word\n");
            let bytes = word.as_bytes();
            let (_guard, root) = temp();
            let error = install(
                &entry("bad", bytes),
                &root.join("vocabularies"),
                &root.join("spellotron-vocabularies.lock"),
                &FakeFetcher::new(bytes),
                false,
            )
            .expect_err(&format!("leading `{prefix}` must be rejected"));

            assert!(
                error.to_string().contains("unsupported CSpell word-list syntax"),
                "leading `{prefix}` produced unexpected error: {error}"
            );
            assert!(
                !root.join("vocabularies/bad.words").exists(),
                "file must not be written for leading `{prefix}`"
            );
        }
    }

    #[test]
    fn trailing_star_operator_is_rejected() {
        let bytes = b"glob*\n";
        let (_guard, root) = temp();
        let error = install(
            &entry("bad", bytes),
            &root.join("vocabularies"),
            &root.join("spellotron-vocabularies.lock"),
            &FakeFetcher::new(bytes),
            false,
        )
        .expect_err("trailing * must be rejected");

        assert!(
            error.to_string().contains("unsupported CSpell word-list syntax"),
            "trailing * produced: {error}"
        );
    }

    #[test]
    fn trailing_plus_operator_is_rejected() {
        let bytes = b"increment+\n";
        let (_guard, root) = temp();
        let error = install(
            &entry("bad", bytes),
            &root.join("vocabularies"),
            &root.join("spellotron-vocabularies.lock"),
            &FakeFetcher::new(bytes),
            false,
        )
        .expect_err("trailing + must be rejected");

        assert!(
            error.to_string().contains("unsupported CSpell word-list syntax"),
            "trailing + produced: {error}"
        );
    }

    #[test]
    fn cpp_exception_is_accepted_despite_trailing_plus() {
        let bytes = b"c++\n";
        let (_guard, root) = temp();
        let _report = install(
            &entry("cpp", bytes),
            &root.join("vocabularies"),
            &root.join("spellotron-vocabularies.lock"),
            &FakeFetcher::new(bytes),
            false,
        )
        .expect("c++ must be accepted");
    }

    #[test]
    fn empty_word_list_is_rejected() {
        let bytes = b"# only a comment\n";
        let (_guard, root) = temp();
        let error = install(
            &entry("bad", bytes),
            &root.join("vocabularies"),
            &root.join("spellotron-vocabularies.lock"),
            &FakeFetcher::new(bytes),
            false,
        )
        .expect_err("empty word list must be rejected");

        assert!(error.to_string().contains("no vocabulary entries"), "empty list produced: {error}");
    }

    #[test]
    fn non_utf8_bytes_are_rejected() {
        let bytes: &[u8] = &[0xff, 0xfe, b'\n'];
        let (_guard, root) = temp();
        let error = install(
            &entry("bad", bytes),
            &root.join("vocabularies"),
            &root.join("spellotron-vocabularies.lock"),
            &FakeFetcher::new(bytes),
            false,
        )
        .expect_err("non-UTF-8 must be rejected");

        assert!(error.to_string().contains("not UTF-8"), "non-UTF-8 produced: {error}");
    }
}
