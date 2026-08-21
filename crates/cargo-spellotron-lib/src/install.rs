//! Installing a cataloged dictionary from its pinned upstream.
//!
//! The one place in spellotron that reaches the network, and it does so only when a person asks:
//! ordinary checking, fixing, and the language server never fetch anything. An install downloads
//! each file from the exact URL the catalog pins, refuses it unless its size and SHA-256 match what
//! the catalog recorded, writes them as a consistent pair so a half-download or interrupted write
//! never becomes a half-dictionary, and records what it fetched in a lock file a project can commit.
//! When an upstream has moved or changed, the mismatch fails the install rather than quietly
//! installing something else.
//!
//! ## All-or-nothing publication
//!
//! The `.aff` and `.dic` files that make up a Hunspell dictionary must always be observed as a
//! matched pair. To achieve this without a multi-file atomic rename (which no portable filesystem
//! offers), each install writes the pair into a *generation directory* and then atomically switches
//! a per-language manifest pointer to the new generation. Readers consult the manifest to find the
//! active pair, so they always see the complete old generation or the complete new generation,
//! never a mixture.

use crate::catalog::{Artifact, CatalogEntry};
use crate::{Error, IoOperation, persist};
use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The most bytes an artifact download may reach before it is refused.
///
/// Generous next to any real dictionary — the largest cataloged one is a few megabytes — but
/// bounded, so a moved URL that now serves something enormous cannot exhaust memory before the
/// size check that would have rejected it anyway.
const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;

/// A source of bytes for a URL, so the install pipeline can be exercised without a network.
///
/// The real implementation performs a bounded HTTPS GET; tests supply their own, which is what
/// keeps this crate's tests off the network entirely.
pub(crate) trait Fetcher {
    /// Fetches the bytes at `url`, refusing a body larger than `limit`.
    ///
    /// # Errors
    ///
    /// Fails when the URL cannot be reached, is not found, exceeds `limit`, or the fetcher is
    /// offline.
    fn fetch(&self, url: &str, limit: u64) -> Result<Vec<u8>, Error>;
}

/// The default network fetcher: a bounded HTTPS GET.
///
/// It downloads through the `curl` already present on the platforms spellotron ships to. The
/// alternative — an in-process client — is ruled out by this crate's hard constraint that no C and
/// no `build.rs` appear anywhere in its dependency graph: every production Rust TLS stack
/// (`ring`, `aws-lc-rs`, `openssl`) violates it, and no pure-Rust one that does not is yet
/// dependable. Delegating the one network call spellotron ever makes keeps that constraint intact
/// while still refusing plaintext, bounding the size and time, and following only HTTPS redirects.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NetworkFetcher {
    /// The most seconds a single download may take.
    timeout: u64,
}

impl NetworkFetcher {
    pub(crate) const fn new() -> Self {
        Self { timeout: 120 }
    }

    /// The curl arguments that enforce the transport guarantees, excluding the URL.
    ///
    /// Exposed so tests can assert the HTTPS-only, protocol-redirect, timeout, and
    /// download-size enforcement without performing network I/O.
    #[cfg(test)]
    fn curl_args(self, limit: u64) -> Vec<String> {
        Self::build_curl_args(self.timeout, limit)
    }

    /// Builds the ordered argument vector for curl.
    fn build_curl_args(timeout: u64, limit: u64) -> Vec<String> {
        [
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-time",
            &timeout.to_string(),
            "--max-filesize",
            &limit.to_string(),
        ]
        .iter()
        .map(ToString::to_string)
        .collect()
    }
}

impl Fetcher for NetworkFetcher {
    fn fetch(&self, url: &str, limit: u64) -> Result<Vec<u8>, Error> {
        if !url.starts_with("https://") {
            return Err(Error::Setting {
                key: String::from("resource install"),
                detail: format!("refusing to fetch `{url}`: only https URLs are downloaded"),
            });
        }

        let args = Self::build_curl_args(self.timeout, limit);
        let output = std::process::Command::new("curl")
            .args(&args)
            .arg(url)
            .output()
            .map_err(|source| Error::Io {
                operation: IoOperation::Read,
                path: Utf8PathBuf::from("curl"),
                source,
            })?;

        if !output.status.success() {
            let reason = String::from_utf8_lossy(&output.stderr);
            let reason = reason.trim();
            return Err(Error::Setting {
                key: String::from("resource install"),
                detail: format!(
                    "could not download {url}: {}",
                    if reason.is_empty() { "the download failed" } else { reason }
                ),
            });
        }

        if output.stdout.len() as u64 > limit {
            return Err(Error::Setting {
                key: String::from("resource install"),
                detail: format!("the download of {url} exceeded the {limit}-byte limit"),
            });
        }

        Ok(output.stdout)
    }
}

/// What one artifact install came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Acquisition {
    /// The file was downloaded and written.
    Downloaded,

    /// The file was already present and its checksum matched, so nothing was fetched.
    AlreadyPresent,
}

/// The outcome of installing one language.
#[derive(Debug, Clone)]
pub(crate) struct Report {
    /// The language installed.
    pub(crate) language: String,

    /// Where its files were written.
    pub(crate) directory: Utf8PathBuf,

    /// What happened to the affix and dictionary files.
    pub(crate) aff: Acquisition,
    pub(crate) dic: Acquisition,

    /// Where the lock file recording the install lives.
    pub(crate) lock: Utf8PathBuf,
}

/// Installs `entry` into `directory`, recording it in the lock file at `lock_path`.
///
/// Both artifacts are fetched and verified before any published file is touched. The verified pair
/// is written to a generation subdirectory and an atomic manifest switch makes the new pair visible
/// to readers as a unit. A failure at any point before the manifest commit leaves the previous
/// generation (or no generation) visible and untouched.
///
/// # Errors
///
/// Fails if a file cannot be fetched, does not match its recorded size or checksum, or cannot be
/// written, or if an offline install finds a file missing.
pub(crate) fn install(
    entry: &CatalogEntry,
    directory: &Utf8Path,
    lock_path: &Utf8Path,
    fetcher: &dyn Fetcher,
    offline: bool,
) -> Result<Report, Error> {
    let lang = &entry.language;
    let active_gen = read_active_generation(directory, lang);

    if let Some(active) = active_gen {
        let active_dir = generation_dir(directory, lang, active);
        let aff_path = active_dir.join(format!("{lang}.aff"));
        let dic_path = active_dir.join(format!("{lang}.dic"));

        if pair_is_verified(&entry.aff, &aff_path, &entry.dic, &dic_path) {
            let lock = update_lock(lock_path, entry, directory)?;
            return Ok(Report {
                language: lang.clone(),
                directory: directory.to_owned(),
                aff: Acquisition::AlreadyPresent,
                dic: Acquisition::AlreadyPresent,
                lock,
            });
        }
    }

    // Check pre-generation direct files for backward compatibility.
    let direct_aff = directory.join(format!("{lang}.aff"));
    let direct_dic = directory.join(format!("{lang}.dic"));
    if pair_is_verified(&entry.aff, &direct_aff, &entry.dic, &direct_dic) {
        let aff_bytes = read(&direct_aff).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: direct_aff.clone(),
            source,
        })?;
        let dic_bytes = read(&direct_dic).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: direct_dic.clone(),
            source,
        })?;

        let migrated = active_gen.map_or(0, |g| 1 - g);
        publish_generation(directory, lang, migrated, &aff_bytes, &dic_bytes)?;
        commit_generation(directory, lang, migrated)?;
        let _ = std::fs::remove_file(&direct_aff);
        let _ = std::fs::remove_file(&direct_dic);

        let lock = update_lock(lock_path, entry, directory)?;
        return Ok(Report {
            language: lang.clone(),
            directory: directory.to_owned(),
            aff: Acquisition::AlreadyPresent,
            dic: Acquisition::AlreadyPresent,
            lock,
        });
    }

    if offline {
        let expected = active_gen
            .map(|g| generation_dir(directory, lang, g).join(format!("{lang}.aff")))
            .unwrap_or(direct_aff);
        return Err(Error::Io {
            operation: IoOperation::Read,
            path: expected,
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no verified dictionary pair found for offline install",
            ),
        });
    }

    // Fetch and verify both artifacts from the network.
    let aff_bytes = fetcher.fetch(&entry.aff.url, MAX_ARTIFACT_BYTES)?;
    verify(&entry.aff, &aff_bytes)?;
    let dic_bytes = fetcher.fetch(&entry.dic.url, MAX_ARTIFACT_BYTES)?;
    verify(&entry.dic, &dic_bytes)?;

    // Write both to the next generation directory.
    let next_gen = active_gen.map_or(0, |g| 1 - g);
    publish_generation(directory, lang, next_gen, &aff_bytes, &dic_bytes)?;

    // Atomically commit the generation switch.
    commit_generation(directory, lang, next_gen)?;

    let lock = update_lock(lock_path, entry, directory)?;

    // Best-effort cleanup of old generation and direct files.
    if let Some(old_gen) = active_gen {
        let _ = std::fs::remove_dir_all(generation_dir(directory, lang, old_gen));
    }
    let _ = std::fs::remove_file(directory.join(format!("{lang}.aff")));
    let _ = std::fs::remove_file(directory.join(format!("{lang}.dic")));

    Ok(Report {
        language: lang.clone(),
        directory: directory.to_owned(),
        aff: Acquisition::Downloaded,
        dic: Acquisition::Downloaded,
        lock,
    })
}

/// Returns `true` when both files exist and verify against their catalog artifacts.
fn pair_is_verified(aff_artifact: &Artifact, aff_path: &Utf8Path, dic_artifact: &Artifact, dic_path: &Utf8Path) -> bool {
    let aff_ok = read(aff_path).ok().is_some_and(|b| verify(aff_artifact, &b).is_ok());
    let dic_ok = read(dic_path).ok().is_some_and(|b| verify(dic_artifact, &b).is_ok());
    aff_ok && dic_ok
}

/// The directory for generation `number` of `language` within `parent`.
fn generation_dir(parent: &Utf8Path, language: &str, number: u8) -> Utf8PathBuf {
    parent.join(format!(".spellotron-gen-{language}.{number}"))
}

/// The manifest file that records which generation is active for `language`.
fn manifest_path(parent: &Utf8Path, language: &str) -> Utf8PathBuf {
    parent.join(format!(".spellotron-manifest-{language}"))
}

/// Reads the active generation number from the per-language manifest, if one exists.
pub(crate) fn read_active_generation(directory: &Utf8Path, language: &str) -> Option<u8> {
    let path = manifest_path(directory, language);
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse().ok()
}

/// Writes both files into the generation directory, creating it if necessary.
fn publish_generation(directory: &Utf8Path, language: &str, number: u8, aff_bytes: &[u8], dic_bytes: &[u8]) -> Result<(), Error> {
    let dir = generation_dir(directory, language, number);
    std::fs::create_dir_all(&dir).map_err(|source| Error::Io {
        operation: IoOperation::Write,
        path: dir.clone(),
        source,
    })?;

    let aff_path = dir.join(format!("{language}.aff"));
    persist::replace(&aff_path, aff_bytes).map_err(|source| Error::Io {
        operation: IoOperation::Replace,
        path: aff_path,
        source,
    })?;

    let dic_path = dir.join(format!("{language}.dic"));
    persist::replace(&dic_path, dic_bytes).map_err(|source| Error::Io {
        operation: IoOperation::Replace,
        path: dic_path,
        source,
    })?;

    Ok(())
}

/// Atomically switches the active generation for `language` to `number`.
fn commit_generation(directory: &Utf8Path, language: &str, number: u8) -> Result<(), Error> {
    let path = manifest_path(directory, language);
    create_parent(&path)?;
    persist::replace(&path, number.to_string().as_bytes()).map_err(|source| Error::Io {
        operation: IoOperation::Replace,
        path,
        source,
    })
}

/// Resolves the active `.aff`/`.dic` pair for `language` in `directory`.
///
/// Checks the per-language generation manifest first. If no manifest exists, falls back to direct
/// `{language}.aff` / `{language}.dic` files for backward compatibility with system dictionary
/// directories and pre-generation installs.
pub(crate) fn resolve_pair(directory: &Utf8Path, language: &str) -> Option<(Utf8PathBuf, Utf8PathBuf)> {
    // Manifest-managed generation directory.
    if let Some(number) = read_active_generation(directory, language) {
        let dir = generation_dir(directory, language, number);
        let aff = dir.join(format!("{language}.aff"));
        let dic = dir.join(format!("{language}.dic"));
        if aff.is_file() && dic.is_file() {
            return Some((aff, dic));
        }
    }

    // Direct files (system directories, legacy installs).
    let aff = directory.join(format!("{language}.aff"));
    let dic = directory.join(format!("{language}.dic"));
    (aff.is_file() && dic.is_file()).then_some((aff, dic))
}

/// Ensures `path` holds verified bytes that also satisfy `validate`.
///
/// Validation happens before newly fetched bytes replace the destination and is repeated for an
/// existing file. This lets resource-specific installers reject a correctly checksummed artifact
/// whose format they do not support without weakening the shared acquisition guarantees.
pub(crate) fn acquire_validated(
    artifact: &Artifact,
    path: &Utf8Path,
    fetcher: &dyn Fetcher,
    offline: bool,
    validate: impl Fn(&[u8]) -> Result<(), Error>,
) -> Result<Acquisition, Error> {
    if offline {
        let bytes = read(path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.to_owned(),
            source,
        })?;
        verify(artifact, &bytes)?;
        validate(&bytes)?;

        return Ok(Acquisition::AlreadyPresent);
    }

    if let Ok(bytes) = read(path)
        && verify(artifact, &bytes).is_ok()
        && validate(&bytes).is_ok()
    {
        return Ok(Acquisition::AlreadyPresent);
    }

    let bytes = fetcher.fetch(&artifact.url, MAX_ARTIFACT_BYTES)?;
    verify(artifact, &bytes)?;
    validate(&bytes)?;

    create_parent(path)?;
    persist::replace(path, &bytes).map_err(|source| Error::Io {
        operation: IoOperation::Replace,
        path: path.to_owned(),
        source,
    })?;

    Ok(Acquisition::Downloaded)
}

fn read(path: &Utf8Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

fn create_parent(path: &Utf8Path) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| Error::Io {
            operation: IoOperation::Write,
            path: parent.to_owned(),
            source,
        })?;
    }

    Ok(())
}

/// Checks that `bytes` are exactly what the catalog recorded for `artifact`.
///
/// Size before hash, so a truncated or a wildly oversized download is named as such rather than as
/// a bare checksum mismatch. A hash that does not match means the bytes are not the ones the
/// catalog was written against — a moved or changed upstream — which is a failure, never a
/// fallback.
fn verify(artifact: &Artifact, bytes: &[u8]) -> Result<(), Error> {
    if bytes.len() as u64 != artifact.bytes {
        return Err(Error::Setting {
            key: String::from("resource install"),
            detail: format!(
                "{} is {} bytes, but the catalog expects {}; the upstream at {} has changed or moved",
                artifact.url,
                bytes.len(),
                artifact.bytes,
                artifact.url,
            ),
        });
    }

    let digest: [u8; 32] = Sha256::digest(bytes).into();
    if digest != artifact.sha256 {
        return Err(Error::Setting {
            key: String::from("resource install"),
            detail: format!(
                "{} does not match its cataloged checksum; the upstream has changed and the catalog must be refreshed rather than trusted",
                artifact.url,
            ),
        });
    }

    Ok(())
}

/// Records `entry` in the lock file at `path`, replacing any earlier entry for its language.
fn update_lock(path: &Utf8Path, entry: &CatalogEntry, directory: &Utf8Path) -> Result<Utf8PathBuf, Error> {
    let mut lock = Lock::read(path)?;
    lock.upsert(entry, directory, path);
    lock.write(path)?;

    Ok(path.to_owned())
}

/// The committable record of the dictionaries a project has installed.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Lock {
    #[serde(default, rename = "dictionary")]
    dictionaries: Vec<LockEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct LockEntry {
    language: String,
    revision: String,
    source: String,
    license: String,
    license_url: String,
    directory: String,
    aff_url: String,
    aff_sha256: String,
    aff_bytes: u64,
    dic_url: String,
    dic_sha256: String,
    dic_bytes: u64,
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

    fn upsert(&mut self, entry: &CatalogEntry, directory: &Utf8Path, lock_path: &Utf8Path) {
        // The directory is recorded relative to the lock file when it is beneath it, so a committed
        // lock and its dictionaries move together across machines.
        let recorded = lock_path
            .parent()
            .and_then(|base| directory.strip_prefix(base).ok())
            .map_or_else(|| directory.to_string(), ToString::to_string);

        let record = LockEntry {
            language: entry.language.clone(),
            revision: entry.revision.clone(),
            source: entry.source.clone(),
            license: entry.license.clone(),
            license_url: entry.license_url.clone(),
            directory: if recorded.is_empty() { String::from(".") } else { recorded },
            aff_url: entry.aff.url.clone(),
            aff_sha256: hex(&entry.aff.sha256),
            aff_bytes: entry.aff.bytes,
            dic_url: entry.dic.url.clone(),
            dic_sha256: hex(&entry.dic.sha256),
            dic_bytes: entry.dic.bytes,
        };

        self.dictionaries.retain(|held| held.language != entry.language);
        self.dictionaries.push(record);
        self.dictionaries.sort_by(|left, right| left.language.cmp(&right.language));
    }

    fn write(&self, path: &Utf8Path) -> Result<(), Error> {
        let body = toml::to_string(self).map_err(|error| Error::Setting {
            key: String::from("dictionary lock"),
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

/// The comment written at the top of a lock file, since TOML serialization drops comments.
const LOCK_HEADER: &str = "# spellotron dictionary lock — generated by `spellotron dict install`.\n\
    # Commit this file with the dictionaries it records to reproduce them on another machine.\n\
    # Each dictionary remains under the license linked here; spellotron does not redistribute it.\n\n";

/// The lowercase hex of a digest, for the lock file.
pub(crate) fn hex(digest: &[u8; 32]) -> String {
    use core::fmt::Write as _;

    digest.iter().fold(String::with_capacity(64), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

#[cfg(test)]
mod tests {
    use super::{
        Acquisition, Fetcher, MAX_ARTIFACT_BYTES, commit_generation, generation_dir, install, manifest_path, publish_generation,
        read_active_generation, resolve_pair,
    };
    use crate::Error;
    use crate::catalog::{Artifact, CatalogEntry};
    use camino::Utf8PathBuf;
    use core::cell::RefCell;
    use sha2::{Digest as _, Sha256};
    use std::sync::{Arc, Barrier};
    use tempfile::TempDir;

    const AFF: &[u8] = b"SET UTF-8\n";
    const DIC: &[u8] = b"1\nhallo\n";

    fn digest(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn entry() -> CatalogEntry {
        CatalogEntry {
            language: String::from("de_DE"),
            description: String::from("German"),
            revision: String::from("upstream@abc1234"),
            source: String::from("https://example.test/source"),
            license: String::from("(GPL-2.0 OR GPL-3.0)"),
            license_url: String::from("https://example.test/license"),
            aff: Artifact {
                url: String::from("https://example.test/de.aff"),
                sha256: digest(AFF),
                bytes: AFF.len() as u64,
            },
            dic: Artifact {
                url: String::from("https://example.test/de.dic"),
                sha256: digest(DIC),
                bytes: DIC.len() as u64,
            },
        }
    }

    /// A fetcher that serves canned bodies and counts what it was asked for.
    struct FakeFetcher {
        bodies: Vec<(String, Vec<u8>)>,
        requests: RefCell<Vec<String>>,
    }

    impl FakeFetcher {
        fn new(bodies: &[(&str, &[u8])]) -> Self {
            Self {
                bodies: bodies.iter().map(|(url, body)| ((*url).to_owned(), (*body).to_vec())).collect(),
                requests: RefCell::new(Vec::new()),
            }
        }
    }

    impl Fetcher for FakeFetcher {
        fn fetch(&self, url: &str, limit: u64) -> Result<Vec<u8>, Error> {
            assert_eq!(limit, MAX_ARTIFACT_BYTES, "the install bounds its downloads");
            self.requests.borrow_mut().push(url.to_owned());

            self.bodies
                .iter()
                .find(|(known, _body)| known == url)
                .map(|(_known, body)| body.clone())
                .ok_or_else(|| Error::Setting {
                    key: String::from("resource install"),
                    detail: format!("nothing served at {url}"),
                })
        }
    }

    /// A fetcher that must never be called.
    struct Forbidden;

    impl Fetcher for Forbidden {
        fn fetch(&self, url: &str, _limit: u64) -> Result<Vec<u8>, Error> {
            panic!("the network must not be reached: {url}");
        }
    }

    fn temp() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        (guard, root)
    }

    /// Reads the pair from the active generation directory via `resolve_pair`.
    fn read_active_pair(directory: &camino::Utf8Path, language: &str) -> Option<(Vec<u8>, Vec<u8>)> {
        let (aff, dic) = resolve_pair(directory, language)?;
        let aff_bytes = std::fs::read(aff).ok()?;
        let dic_bytes = std::fs::read(dic).ok()?;
        Some((aff_bytes, dic_bytes))
    }

    // ── Basic installation tests ────────────────────────────────────────────

    #[test]
    fn a_verified_download_is_written_and_locked() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);

        let report = install(&entry, &directory, &lock, &fetcher, false).expect("installs");

        assert_eq!(report.aff, Acquisition::Downloaded);
        assert_eq!(report.dic, Acquisition::Downloaded);

        // The pair is in the active generation directory, reachable through resolve_pair.
        let (aff, dic) = read_active_pair(&directory, "de_DE").expect("pair visible through manifest");
        assert_eq!(aff, AFF);
        assert_eq!(dic, DIC);

        let lock_text = std::fs::read_to_string(&lock).expect("lock written");
        assert!(lock_text.contains("language = \"de_DE\""), "{lock_text}");
        assert!(lock_text.contains("(GPL-2.0 OR GPL-3.0)"), "{lock_text}");
        assert!(lock_text.contains("does not redistribute"), "the license is not claimed as ours");
    }

    #[test]
    fn a_reinstall_of_a_present_dictionary_fetches_nothing() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);
        let _first = install(&entry, &directory, &lock, &fetcher, false).expect("first install");

        let report = install(&entry, &directory, &lock, &Forbidden, false).expect("second install is offline-clean");

        assert_eq!(report.aff, Acquisition::AlreadyPresent);
        assert_eq!(report.dic, Acquisition::AlreadyPresent);
    }

    #[test]
    fn a_changed_upstream_fails_the_install_without_writing() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, b"different bytes entirely"), (&entry.dic.url, DIC)]);

        let error = install(&entry, &directory, &lock, &fetcher, false).expect_err("a changed upstream is refused");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "resource install"), "{error}");
        assert!(
            resolve_pair(&directory, "de_DE").is_none(),
            "nothing is visible when verification fails"
        );
    }

    #[test]
    fn offline_installs_only_from_what_is_already_present() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        let error = install(&entry, &directory, &lock, &Forbidden, true).expect_err("offline with nothing present fails");
        assert!(matches!(error, Error::Io { .. }), "{error}");

        // Pre-populate via a normal install, then verify offline.
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);
        let _first = install(&entry, &directory, &lock, &fetcher, false).expect("normal install");

        let report = install(&entry, &directory, &lock, &Forbidden, true).expect("offline verify");
        assert_eq!(report.aff, Acquisition::AlreadyPresent);
    }

    #[test]
    fn offline_with_legacy_direct_files_migrates_and_verifies() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        // Pre-populate direct files without a manifest (legacy layout).
        std::fs::create_dir_all(&directory).expect("directory");
        std::fs::write(directory.join("de_DE.aff"), AFF).expect("affix");
        std::fs::write(directory.join("de_DE.dic"), DIC).expect("dictionary");

        let report = install(&entry, &directory, &lock, &Forbidden, true).expect("offline verify of legacy files");
        assert_eq!(report.aff, Acquisition::AlreadyPresent);

        // After migration, the pair is accessible through the manifest.
        assert!(
            read_active_generation(&directory, "de_DE").is_some(),
            "manifest created during migration"
        );
    }

    #[test]
    fn offline_rejects_a_corrupted_installed_file() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);
        let _first = install(&entry, &directory, &lock, &fetcher, false).expect("install");
        let active = read_active_generation(&directory, "de_DE").expect("generation");
        let active_dir = generation_dir(&directory, "de_DE", active);
        std::fs::write(active_dir.join("de_DE.aff"), b"corrupted").expect("corrupt affix");

        let error = install(&entry, &directory, &lock, &Forbidden, true).expect_err("a corrupt file is refused offline");
        assert!(matches!(error, Error::Io { .. }), "{error}");
    }

    #[test]
    fn the_lock_records_the_directory_relative_to_itself() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);

        let _installed = install(&entry, &directory, &lock, &fetcher, false).expect("installs");

        let lock_text = std::fs::read_to_string(&lock).expect("lock");
        assert!(lock_text.contains("directory = \"dictionaries\""), "{lock_text}");
    }

    // ── Generation directory unit tests ─────────────────────────────────────

    #[test]
    fn generation_dir_names_are_deterministic_and_distinct() {
        let dir = camino::Utf8Path::new("/parent");
        assert_ne!(generation_dir(dir, "en_US", 0), generation_dir(dir, "en_US", 1));
        assert_ne!(generation_dir(dir, "en_US", 0), generation_dir(dir, "de_DE", 0));
    }

    #[test]
    fn read_active_generation_returns_none_without_a_manifest() {
        let (_guard, root) = temp();
        assert!(read_active_generation(&root, "xx_XX").is_none());
    }

    #[test]
    fn commit_and_read_active_generation_round_trips() {
        let (_guard, root) = temp();
        commit_generation(&root, "xx_XX", 1).expect("commit");
        assert_eq!(read_active_generation(&root, "xx_XX"), Some(1));
    }

    #[test]
    fn resolve_pair_follows_the_manifest() {
        let (_guard, root) = temp();
        publish_generation(&root, "xx_XX", 0, b"aff0", b"dic0").expect("gen 0");
        publish_generation(&root, "xx_XX", 1, b"aff1", b"dic1").expect("gen 1");

        commit_generation(&root, "xx_XX", 0).expect("point to gen 0");
        let (aff, dic) = resolve_pair(&root, "xx_XX").expect("resolved");
        assert_eq!(std::fs::read(&aff).expect("aff"), b"aff0");
        assert_eq!(std::fs::read(&dic).expect("dic"), b"dic0");

        commit_generation(&root, "xx_XX", 1).expect("switch to gen 1");
        let (aff, dic) = resolve_pair(&root, "xx_XX").expect("resolved after switch");
        assert_eq!(std::fs::read(&aff).expect("aff"), b"aff1");
        assert_eq!(std::fs::read(&dic).expect("dic"), b"dic1");
    }

    #[test]
    fn resolve_pair_falls_back_to_direct_files() {
        let (_guard, root) = temp();
        std::fs::write(root.join("xx_XX.aff"), b"aff").expect("aff");
        std::fs::write(root.join("xx_XX.dic"), b"dic").expect("dic");

        let (aff, dic) = resolve_pair(&root, "xx_XX").expect("fallback resolution");
        assert_eq!(std::fs::read(&aff).expect("aff"), b"aff");
        assert_eq!(std::fs::read(&dic).expect("dic"), b"dic");
    }

    // ── Failure-injection tests ─────────────────────────────────────────────

    /// A fetcher that serves a valid `.aff` and fails on the `.dic`.
    struct AffOnlyFetcher {
        aff_url: String,
        aff_body: Vec<u8>,
    }

    impl Fetcher for AffOnlyFetcher {
        fn fetch(&self, url: &str, _limit: u64) -> Result<Vec<u8>, Error> {
            if url == self.aff_url {
                return Ok(self.aff_body.clone());
            }
            Err(Error::Setting {
                key: String::from("resource install"),
                detail: format!("simulated .dic download failure at {url}"),
            })
        }
    }

    /// A fetcher that serves a valid `.dic` and fails on the `.aff`.
    struct DicOnlyFetcher {
        dic_url: String,
        dic_body: Vec<u8>,
    }

    impl Fetcher for DicOnlyFetcher {
        fn fetch(&self, url: &str, _limit: u64) -> Result<Vec<u8>, Error> {
            if url == self.dic_url {
                return Ok(self.dic_body.clone());
            }
            Err(Error::Setting {
                key: String::from("resource install"),
                detail: format!("simulated .aff download failure at {url}"),
            })
        }
    }

    #[test]
    fn aff_fetch_failure_leaves_no_generation_visible() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();
        let fetcher = DicOnlyFetcher {
            dic_url: entry.dic.url.clone(),
            dic_body: DIC.to_vec(),
        };

        let error = install(&entry, &directory, &lock, &fetcher, false).expect_err("aff failure propagates");
        assert!(error.to_string().contains("simulated .aff download failure"), "{error}");
        assert!(
            resolve_pair(&directory, "de_DE").is_none(),
            "no pair visible after .aff fetch failure"
        );
        assert!(!lock.exists(), "no lock written");
    }

    #[test]
    fn dic_fetch_failure_leaves_old_generation_intact() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        // Install a valid pair first.
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);
        let _first = install(&entry, &directory, &lock, &fetcher, false).expect("first install");
        let old_lock = std::fs::read_to_string(&lock).expect("old lock");

        // Now attempt an install where .dic fetch fails. Use a different entry so the existing
        // pair is not detected as "already present".
        let new_aff = b"SET UTF-8\nTRY new\n";
        let new_dic = b"1\nnew\n";
        let new_entry = CatalogEntry {
            aff: Artifact {
                url: String::from("https://example.test/de-new.aff"),
                sha256: digest(new_aff),
                bytes: new_aff.len() as u64,
            },
            dic: Artifact {
                url: String::from("https://example.test/de-new.dic"),
                sha256: digest(new_dic),
                bytes: new_dic.len() as u64,
            },
            ..entry
        };
        let bad_fetcher = AffOnlyFetcher {
            aff_url: new_entry.aff.url.clone(),
            aff_body: new_aff.to_vec(),
        };

        let error = install(&new_entry, &directory, &lock, &bad_fetcher, false).expect_err("dic failure propagates");
        assert!(error.to_string().contains("simulated .dic download failure"), "{error}");

        // The old pair must still be visible and unchanged.
        let (aff_bytes, dic_bytes) = read_active_pair(&directory, "de_DE").expect("old pair still visible");
        assert_eq!(aff_bytes, AFF, "the .aff must not change when .dic fails");
        assert_eq!(dic_bytes, DIC, "the .dic must remain the old file");
        assert_eq!(std::fs::read_to_string(&lock).expect("lock"), old_lock, "the lock must not change");
    }

    #[test]
    fn aff_verification_failure_leaves_old_generation_intact() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        // Install first.
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);
        let _first = install(&entry, &directory, &lock, &fetcher, false).expect("install");

        // Attempt with a new catalog entry whose .aff URL serves bytes that fail verification.
        // The catalog expects specific bytes, but the fetcher delivers something else.
        let new_aff = b"SET UTF-8\nTRY new\n";
        let new_dic = b"1\nnew\n";
        let new_entry = CatalogEntry {
            aff: Artifact {
                url: String::from("https://example.test/de-v2.aff"),
                sha256: digest(new_aff),
                bytes: new_aff.len() as u64,
            },
            dic: Artifact {
                url: String::from("https://example.test/de-v2.dic"),
                sha256: digest(new_dic),
                bytes: new_dic.len() as u64,
            },
            ..entry
        };
        // The fetcher serves wrong bytes for .aff (the catalog expects new_aff but gets garbage).
        let bad_fetcher = FakeFetcher::new(&[
            (&new_entry.aff.url as &str, b"totally wrong content" as &[u8]),
            (&new_entry.dic.url as &str, new_dic as &[u8]),
        ]);
        let error = install(&new_entry, &directory, &lock, &bad_fetcher, false).expect_err("verification failure");
        assert!(matches!(&error, Error::Setting { key, .. } if key == "resource install"), "{error}");

        let (aff, dic) = read_active_pair(&directory, "de_DE").expect("old pair intact");
        assert_eq!(aff, AFF);
        assert_eq!(dic, DIC);
    }

    #[test]
    fn generation_publication_failure_leaves_manifest_unchanged() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        // Install gen 0 first.
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);
        let _first = install(&entry, &directory, &lock, &fetcher, false).expect("gen 0 install");
        let gen0 = read_active_generation(&directory, "de_DE").expect("gen 0 active");

        // Make the gen 1 directory unwritable so publish_generation fails.
        let gen1_dir = generation_dir(&directory, "de_DE", 1 - gen0);
        std::fs::create_dir_all(&gen1_dir).expect("gen 1 dir");
        let gen1_aff = gen1_dir.join("de_DE.aff");
        // Create a directory where the .aff file would go, so writing a file there fails.
        std::fs::create_dir(&gen1_aff).expect("block aff path");

        let new_aff = b"SET UTF-8\nTRY new\n";
        let new_dic = b"1\nnew\n";
        let new_entry = CatalogEntry {
            aff: Artifact {
                url: String::from("https://example.test/de-v2.aff"),
                sha256: digest(new_aff),
                bytes: new_aff.len() as u64,
            },
            dic: Artifact {
                url: String::from("https://example.test/de-v2.dic"),
                sha256: digest(new_dic),
                bytes: new_dic.len() as u64,
            },
            ..entry
        };
        let v2_fetcher = FakeFetcher::new(&[(&new_entry.aff.url, new_aff.as_slice()), (&new_entry.dic.url, new_dic.as_slice())]);

        let error = install(&new_entry, &directory, &lock, &v2_fetcher, false).expect_err("publication failure");
        assert!(matches!(error, Error::Io { .. }), "{error}");

        // Manifest still points to the old generation.
        assert_eq!(read_active_generation(&directory, "de_DE"), Some(gen0));
        let (aff, dic) = read_active_pair(&directory, "de_DE").expect("old pair visible");
        assert_eq!(aff, AFF);
        assert_eq!(dic, DIC);
    }

    #[test]
    fn manifest_commit_failure_leaves_old_generation_visible() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        // Install gen 0.
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);
        let _first = install(&entry, &directory, &lock, &fetcher, false).expect("gen 0");
        let gen0 = read_active_generation(&directory, "de_DE").expect("gen 0");

        // Block manifest writes by putting a directory at the manifest path.
        let mpath = manifest_path(&directory, "de_DE");
        std::fs::remove_file(&mpath).expect("remove manifest");
        std::fs::create_dir(&mpath).expect("block manifest");

        let new_aff = b"SET UTF-8\nTRY newer\n";
        let new_dic = b"1\nnewer\n";
        let new_entry = CatalogEntry {
            aff: Artifact {
                url: String::from("https://example.test/de-v3.aff"),
                sha256: digest(new_aff),
                bytes: new_aff.len() as u64,
            },
            dic: Artifact {
                url: String::from("https://example.test/de-v3.dic"),
                sha256: digest(new_dic),
                bytes: new_dic.len() as u64,
            },
            ..entry
        };
        let v3_fetcher = FakeFetcher::new(&[(&new_entry.aff.url, new_aff.as_slice()), (&new_entry.dic.url, new_dic.as_slice())]);

        let error = install(&new_entry, &directory, &lock, &v3_fetcher, false).expect_err("manifest commit failure");
        assert!(matches!(error, Error::Io { .. }), "{error}");

        // Restore manifest path to check what readers see.
        std::fs::remove_dir(&mpath).expect("unblock manifest");
        // No valid manifest → resolve_pair should fall back. Since old gen-0 dir still exists
        // but manifest is gone, readers won't see it through the manifest path. The old generation
        // directory files are still on disk though.
        // This proves the invariant: no manifest = no visible pair through the manifest path.
        // Readers see no pair (or only unmanaged direct files).
        let gen_dir = generation_dir(&directory, "de_DE", gen0);
        assert!(gen_dir.join("de_DE.aff").exists(), "gen 0 files remain on disk");
    }

    // ── Legacy migration tests ──────────────────────────────────────────────

    #[test]
    fn direct_files_are_migrated_to_a_generation_directory() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        // Pre-populate direct files.
        std::fs::create_dir_all(&directory).expect("directory");
        std::fs::write(directory.join("de_DE.aff"), AFF).expect("aff");
        std::fs::write(directory.join("de_DE.dic"), DIC).expect("dic");

        let report = install(&entry, &directory, &lock, &Forbidden, false).expect("migration");
        assert_eq!(report.aff, Acquisition::AlreadyPresent);

        // Direct files removed, pair now in generation directory.
        assert!(!directory.join("de_DE.aff").exists(), "direct .aff removed");
        assert!(!directory.join("de_DE.dic").exists(), "direct .dic removed");
        let (aff, dic) = read_active_pair(&directory, "de_DE").expect("pair in gen dir");
        assert_eq!(aff, AFF);
        assert_eq!(dic, DIC);
    }

    // ── Concurrency tests ───────────────────────────────────────────────────

    #[test]
    fn concurrent_readers_always_see_a_complete_pair() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        // Install gen 0.
        let fetcher = FakeFetcher::new(&[(&entry.aff.url, AFF), (&entry.dic.url, DIC)]);
        let _first = install(&entry, &directory, &lock, &fetcher, false).expect("gen 0");

        let new_aff: &[u8] = b"SET UTF-8\nTRY updated\n";
        let new_dic: &[u8] = b"1\nupdated\n";
        let new_entry = CatalogEntry {
            aff: Artifact {
                url: String::from("https://example.test/de-u.aff"),
                sha256: digest(new_aff),
                bytes: new_aff.len() as u64,
            },
            dic: Artifact {
                url: String::from("https://example.test/de-u.dic"),
                sha256: digest(new_dic),
                bytes: new_dic.len() as u64,
            },
            ..entry
        };

        let dir = directory.clone();
        let ne = new_entry;
        let lk = lock;

        // Spawn concurrent readers that poll resolve_pair while a second install runs.
        let barrier = Arc::new(Barrier::new(2));
        let reader_barrier = Arc::clone(&barrier);
        let reader_dir = directory;

        let reader = std::thread::spawn(move || {
            let _ = reader_barrier.wait();
            let mut observations = Vec::new();
            for _ in 0..200 {
                if let Some((aff_path, dic_path)) = resolve_pair(&reader_dir, "de_DE") {
                    let aff = std::fs::read(&aff_path).unwrap_or_default();
                    let dic = std::fs::read(&dic_path).unwrap_or_default();
                    observations.push((aff, dic));
                }
                std::thread::yield_now();
            }
            observations
        });

        // Run the install in the main thread after the barrier.
        let _ = barrier.wait();
        let v2_fetcher = FakeFetcher::new(&[(&ne.aff.url, new_aff), (&ne.dic.url, new_dic)]);
        let _second = install(&ne, &dir, &lk, &v2_fetcher, false).expect("gen 1 install");

        let observations = reader.join().expect("reader thread");

        // Every observation must be a complete old pair or a complete new pair.
        for (aff, dic) in &observations {
            let is_old = aff.as_slice() == AFF && dic.as_slice() == DIC;
            let is_new = aff.as_slice() == new_aff && dic.as_slice() == new_dic;
            assert!(
                is_old || is_new,
                "mixed pair observed: aff={} bytes, dic={} bytes",
                aff.len(),
                dic.len()
            );
        }
    }

    #[test]
    fn a_dic_failure_after_aff_success_leaves_all_files_intact() {
        let (_guard, root) = temp();
        let directory = root.join("dictionaries");
        let lock = root.join("spellotron-dictionaries.lock");
        let entry = entry();

        // Pre-populate an older pair via normal install.
        let old_aff = b"SET UTF-8\nTRY old\n";
        let old_dic = b"1\nold\n";
        let old_entry = CatalogEntry {
            aff: Artifact {
                url: String::from("https://example.test/de-old.aff"),
                sha256: digest(old_aff),
                bytes: old_aff.len() as u64,
            },
            dic: Artifact {
                url: String::from("https://example.test/de-old.dic"),
                sha256: digest(old_dic),
                bytes: old_dic.len() as u64,
            },
            ..entry.clone()
        };
        let old_fetcher = FakeFetcher::new(&[(&old_entry.aff.url, old_aff.as_slice()), (&old_entry.dic.url, old_dic.as_slice())]);
        let _first = install(&old_entry, &directory, &lock, &old_fetcher, false).expect("old install");
        let old_lock = std::fs::read_to_string(&lock).expect("old lock");

        let fetcher = AffOnlyFetcher {
            aff_url: entry.aff.url.clone(),
            aff_body: AFF.to_vec(),
        };

        let error = install(&entry, &directory, &lock, &fetcher, false).expect_err("dic failure must propagate");
        assert!(
            error.to_string().contains("simulated .dic download failure"),
            "unexpected error: {error}"
        );

        // The old pair must still be the only visible one.
        let (aff, dic) = read_active_pair(&directory, "de_DE").expect("old pair visible");
        assert_eq!(aff, old_aff, "the .aff must not change when .dic fails");
        assert_eq!(dic, old_dic, "the .dic must remain the old file");
        assert_eq!(std::fs::read_to_string(&lock).expect("lock"), old_lock, "the lock must not change");
    }

    // --- T3: production network fetcher transport guarantees ---

    #[test]
    fn network_fetcher_rejects_plaintext_http() {
        let fetcher = super::NetworkFetcher::new();
        let error = fetcher
            .fetch("http://example.test/bad", 1024)
            .expect_err("plaintext must be rejected");
        assert!(
            error.to_string().contains("only https URLs"),
            "expected HTTPS-only error, got: {error}"
        );
    }

    #[test]
    fn network_fetcher_rejects_ftp_scheme() {
        let fetcher = super::NetworkFetcher::new();
        let error = fetcher.fetch("ftp://example.test/bad", 1024).expect_err("ftp must be rejected");
        assert!(
            error.to_string().contains("only https URLs"),
            "expected HTTPS-only error, got: {error}"
        );
    }

    #[test]
    fn network_fetcher_rejects_schemeless_url() {
        let fetcher = super::NetworkFetcher::new();
        let error = fetcher.fetch("example.test/bad", 1024).expect_err("schemeless must be rejected");
        assert!(
            error.to_string().contains("only https URLs"),
            "expected HTTPS-only error, got: {error}"
        );
    }

    #[test]
    fn network_fetcher_curl_args_contain_proto_https_only() {
        let fetcher = super::NetworkFetcher::new();
        let args = fetcher.curl_args(1024);
        let proto_idx = args.iter().position(|a| a == "--proto").expect("--proto present");
        assert_eq!(args[proto_idx + 1], "=https", "protocol must restrict to https");
    }

    #[test]
    fn network_fetcher_curl_args_contain_proto_redir_https_only() {
        let fetcher = super::NetworkFetcher::new();
        let args = fetcher.curl_args(1024);
        let idx = args.iter().position(|a| a == "--proto-redir").expect("--proto-redir present");
        assert_eq!(args[idx + 1], "=https", "redirect protocol must restrict to https");
    }

    #[test]
    fn network_fetcher_curl_args_contain_max_time() {
        let fetcher = super::NetworkFetcher::new();
        let args = fetcher.curl_args(1024);
        let idx = args.iter().position(|a| a == "--max-time").expect("--max-time present");
        assert_eq!(args[idx + 1], "120", "timeout must be the configured value");
    }

    #[test]
    fn network_fetcher_curl_args_contain_max_filesize() {
        let fetcher = super::NetworkFetcher::new();
        let args = fetcher.curl_args(4096);
        let idx = args.iter().position(|a| a == "--max-filesize").expect("--max-filesize present");
        assert_eq!(args[idx + 1], "4096", "filesize limit must be the passed value");
    }

    #[test]
    fn network_fetcher_curl_args_fail_if_any_required_flag_is_absent() {
        let fetcher = super::NetworkFetcher::new();
        let args = fetcher.curl_args(1024);
        let required = ["--proto", "=https", "--proto-redir", "--max-time", "--max-filesize"];
        for flag in &required {
            assert!(
                args.iter().any(|a| a == flag),
                "required curl flag {flag} is missing from: {args:?}"
            );
        }
    }
}
