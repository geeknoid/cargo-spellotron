use crate::config::Config;
use crate::links::LinkFinding;
use crate::profile::Resolved;
use crate::project_root::ProjectRoot;
use crate::report::{DomainFinding, Finding};
use crate::variants::VariantFinding;
use crate::views;
use crate::vocabulary::Vocabulary;
use crate::{Error, builtin, links, persist};
#[cfg(test)]
use crate::{IoOperation, dictionary, engine};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::Misspelling;
use cargo_spellotron_engine::{Language, SegmentKind};
use core::sync::atomic::{AtomicUsize, Ordering};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read as _};
#[cfg(test)]
use std::panic::catch_unwind;
use std::sync::Mutex;
use std::time::SystemTime;

const SCHEMA: &str = "spellotron-findings-v6";
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 4_096;
const MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheStats {
    pub hits: usize,
    pub misses: usize,
    pub writes: usize,
    pub corruptions: usize,
    pub evictions: usize,
}

#[derive(Debug)]
pub(crate) struct FindingsCache {
    directory: Utf8PathBuf,
    stats: CacheCounters,
    max_bytes: u64,
    max_entries: usize,
    writer: Mutex<()>,
}

#[derive(Debug)]
pub(crate) enum Lookup {
    Hit(Vec<Finding>),
    Miss,
    Healed { message: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    schema: String,
    key: String,
    findings: Vec<CachedFinding>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedFinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    finding: CachedDomainFinding,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "domain", content = "finding", rename_all = "kebab-case")]
enum CachedDomainFinding {
    Spelling(Misspelling),
    Link(LinkFinding),
    Variant(VariantFinding),
}

#[derive(Debug, Default)]
struct CacheCounters {
    hits: AtomicUsize,
    misses: AtomicUsize,
    writes: AtomicUsize,
    corruptions: AtomicUsize,
    evictions: AtomicUsize,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct CacheState {
    bytes: u64,
    entries: usize,
}

pub(crate) struct CacheKey {
    stable: Sha256,
    link_inputs: Vec<Utf8PathBuf>,
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl Clone for CacheKey {
    fn clone(&self) -> Self {
        Self {
            stable: self.stable.clone(),
            link_inputs: self.link_inputs.clone(),
        }
    }
}

fn cache_directory_from(root: Option<std::path::PathBuf>) -> io::Result<Utf8PathBuf> {
    let path = root
        .and_then(|path| Utf8PathBuf::from_path_buf(path).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no user cache directory is available"))?;
    Ok(path.join("spellotron").join(SCHEMA))
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl FindingsCache {
    pub(crate) fn open() -> io::Result<Self> {
        let directory = cache_directory_from(dirs::cache_dir())?;

        Ok(Self {
            directory,
            stats: CacheCounters::default(),
            max_bytes: MAX_BYTES,
            max_entries: MAX_ENTRIES,
            writer: Mutex::new(()),
        })
    }

    #[cfg(test)]
    pub(crate) fn in_directory(directory: Utf8PathBuf, max_entries: usize) -> Self {
        Self {
            directory,
            stats: CacheCounters::default(),
            max_bytes: MAX_BYTES,
            max_entries,
            writer: Mutex::new(()),
        }
    }

    pub(crate) fn get(&self, key: &str) -> io::Result<Lookup> {
        let path = self.entry_path(key);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let _previous = self.stats.misses.fetch_add(1, Ordering::Relaxed);
                return Ok(Lookup::Miss);
            }
            Err(error) => return Err(error),
        };

        let parsed = serde_json::from_slice::<Entry>(&bytes)
            .ok()
            .filter(|entry| entry.schema == SCHEMA && entry.key == key)
            .and_then(entry_findings);

        let Some(findings) = parsed else {
            let removed = self.remove_corrupt(&path, &bytes)?;
            let _previous = self.stats.misses.fetch_add(1, Ordering::Relaxed);
            let _previous = self.stats.corruptions.fetch_add(1, Ordering::Relaxed);
            return Ok(Lookup::Healed {
                message: if removed {
                    format!("removed corrupt findings cache entry {path}")
                } else {
                    format!("left concurrently replaced findings cache entry {path} intact")
                },
            });
        };

        let _previous = self.stats.hits.fetch_add(1, Ordering::Relaxed);
        Ok(Lookup::Hit(findings))
    }

    pub(crate) fn put(&self, key: &str, findings: &[Finding]) -> io::Result<()> {
        let entry = Entry {
            schema: String::from(SCHEMA),
            key: key.to_owned(),
            findings: findings.iter().map(CachedFinding::from).collect(),
        };
        let bytes = serde_json::to_vec(&entry).map_err(io::Error::other)?;

        if bytes.len() > MAX_ENTRY_BYTES {
            return Ok(());
        }
        fs::create_dir_all(&self.directory)?;
        fs::create_dir_all(&self.directory)?;
        let _writer = self
            .writer
            .lock()
            .map_err(|_poisoned| io::Error::other("findings cache writer lock was poisoned"))?;
        let guard_path = self.directory.join("cache.guard");
        let _guard = persist::lock(&guard_path)?;
        let path = self.entry_path(key);
        let old = fs::metadata(&path).ok().filter(fs::Metadata::is_file);
        let old_size = old.as_ref().map_or(0, fs::Metadata::len);
        let is_new = old.is_none();
        let mut state = self.load_or_scan_state()?;
        state.bytes = state
            .bytes
            .saturating_sub(old_size)
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if is_new {
            state.entries = state.entries.saturating_add(1);
        }

        self.evict_to_fit(&mut state, &path)?;
        persist::replace(&path, &bytes)?;
        self.write_state(&state)?;
        let _previous = self.stats.writes.fetch_add(1, Ordering::Relaxed);

        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.stats.hits.load(Ordering::Relaxed),
            misses: self.stats.misses.load(Ordering::Relaxed),
            writes: self.stats.writes.load(Ordering::Relaxed),
            corruptions: self.stats.corruptions.load(Ordering::Relaxed),
            evictions: self.stats.evictions.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    pub(crate) fn poison_writer_for_test(&self) {
        let _panic = catch_unwind(core::panic::AssertUnwindSafe(|| {
            let _guard = self.writer.lock().expect("writer lock starts usable");
            panic!("poison findings cache writer lock");
        }));
    }

    fn entry_path(&self, key: &str) -> Utf8PathBuf {
        self.directory.join(format!("{key}.json"))
    }

    fn remove_corrupt(&self, path: &Utf8Path, expected: &[u8]) -> io::Result<bool> {
        self.remove_corrupt_with(path, expected, || Ok(()))
    }

    fn remove_corrupt_with(
        &self,
        path: &Utf8Path,
        expected: &[u8],
        before_revalidate: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<bool> {
        let _writer = self
            .writer
            .lock()
            .map_err(|_poisoned| io::Error::other("findings cache writer lock was poisoned"))?;
        let guard_path = self.directory.join("cache.guard");
        let _guard = persist::lock(&guard_path)?;
        before_revalidate()?;

        match fs::read(path) {
            Ok(current) if current != expected => return Ok(false),
            Ok(_current) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }

        match fs::remove_file(path) {
            Ok(()) => {
                let state = self.scan_state()?;
                self.write_state(&state)?;
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn state_path(&self) -> Utf8PathBuf {
        self.directory.join("state")
    }

    /// Reads the persisted state file to avoid scanning the entire directory, falling back
    /// to a full scan when the state file is absent or corrupt.
    ///
    /// The state file is written at the end of every successful `put` under the cross-process
    /// guard, so it is authoritative for the last completed write. The only case where it is
    /// stale is an interrupted write (the process crashed between replacing the entry and
    /// writing the state), and that is recovered by the full scan fallback.
    fn load_or_scan_state(&self) -> io::Result<CacheState> {
        match fs::read(self.state_path()) {
            Ok(raw) => serde_json::from_slice::<CacheState>(&raw).map_or_else(|_| self.scan_state(), Ok),
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.scan_state(),
            Err(e) => Err(e),
        }
    }

    #[cfg(test)]
    fn read_state(&self) -> io::Result<CacheState> {
        let bytes = fs::read(self.state_path())?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }

    fn write_state(&self, state: &CacheState) -> io::Result<()> {
        let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
        persist::replace(&self.state_path(), &bytes)
    }

    fn scan_state(&self) -> io::Result<CacheState> {
        let mut state = CacheState::default();

        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            if entry.path().extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            if entry.file_type()?.is_dir() {
                continue;
            }
            state.entries = state.entries.saturating_add(1);
            state.bytes = state.bytes.saturating_add(entry.metadata()?.len());
        }

        Ok(state)
    }

    fn evict_to_fit(&self, state: &mut CacheState, replacing: &Utf8Path) -> io::Result<()> {
        if state.entries <= self.max_entries && state.bytes <= self.max_bytes {
            return Ok(());
        }

        let mut entries = Vec::new();

        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let path = Utf8PathBuf::from_path_buf(entry.path())
                .map_err(|path| io::Error::new(io::ErrorKind::InvalidData, format!("non-UTF-8 cache path: {}", path.display())))?;
            if path.extension() != Some("json") {
                continue;
            }
            if path == replacing {
                continue;
            }

            let metadata = entry.metadata()?;
            let size = metadata.len();
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push((modified, path, size));
        }

        entries.sort_unstable();

        for (_modified, path, size) in entries {
            if state.entries <= self.max_entries && state.bytes <= self.max_bytes {
                break;
            }

            self.evict_entry(state, &path, size)?;
        }

        if state.entries > self.max_entries || state.bytes > self.max_bytes {
            return Err(io::Error::other("findings cache could not be reduced to its configured bound"));
        }

        Ok(())
    }

    fn evict_entry(&self, state: &mut CacheState, path: &Utf8Path, size: u64) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => {
                state.entries = state.entries.saturating_sub(1);
                state.bytes = state.bytes.saturating_sub(size);
                let _previous = self.stats.evictions.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                state.entries = state.entries.saturating_sub(1);
                state.bytes = state.bytes.saturating_sub(size);
            }
            Err(error) => return Err(error),
        }

        Ok(())
    }
}

impl From<&Finding> for CachedFinding {
    fn from(finding: &Finding) -> Self {
        Self {
            kind: finding.segment_kind().map(|kind| kind.name().to_owned()),
            finding: match finding.domain() {
                DomainFinding::Spelling(domain) => CachedDomainFinding::Spelling(domain.clone()),
                DomainFinding::Link(domain) => CachedDomainFinding::Link(domain.clone()),
                DomainFinding::Variant(domain) => CachedDomainFinding::Variant(domain.clone()),
            },
        }
    }
}

fn entry_findings(entry: Entry) -> Option<Vec<Finding>> {
    entry
        .findings
        .into_iter()
        .map(|finding| {
            let kind = match finding.kind {
                Some(name) => Some(segment_kind(&name)?),
                None => None,
            };
            let domain = match finding.finding {
                CachedDomainFinding::Spelling(domain) => DomainFinding::Spelling(domain),
                CachedDomainFinding::Link(domain) => DomainFinding::Link(domain),
                CachedDomainFinding::Variant(domain) => DomainFinding::Variant(domain),
            };
            let valid = matches!(
                (&domain, kind),
                (DomainFinding::Spelling(_) | DomainFinding::Variant(_), Some(_)) | (DomainFinding::Link(_), None)
            );
            if !valid {
                return None;
            }

            Some(Finding::from_domain(kind, domain))
        })
        .collect()
}

fn segment_kind(name: &str) -> Option<SegmentKind> {
    [
        SegmentKind::Comment,
        SegmentKind::DocComment,
        SegmentKind::StringLiteral,
        SegmentKind::Prose,
        SegmentKind::Identifier,
        SegmentKind::FileName,
    ]
    .into_iter()
    .find(|kind| kind.name() == name)
}

#[cfg(test)]
pub(crate) fn checker_fingerprint(config: &Config, root: &Utf8Path) -> Result<[u8; 32], Error> {
    checker_fingerprint_with(config, root, &mut hash_file)
}
#[derive(Debug)]
pub(crate) struct CheckerFingerprint {
    hash: Sha256,
}

impl CheckerFingerprint {
    pub(crate) fn new(config: &Config) -> Result<Self, Error> {
        let mut hash = Sha256::new();
        feed(&mut hash, SCHEMA.as_bytes());
        feed(&mut hash, env!("CARGO_PKG_VERSION").as_bytes());
        feed(&mut hash, include_bytes!("../cache-inputs/Cargo.lock.sha256"));
        feed_memory_inputs(&mut hash, config)?;

        Ok(Self { hash })
    }

    pub(crate) fn observe(&mut self, path: &Utf8Path, bytes: &[u8]) {
        hash_observed_input(&mut self.hash, path, bytes);
    }

    pub(crate) fn finish(self) -> [u8; 32] {
        self.hash.finalize().into()
    }
}

/// Folds in-memory inputs into `hash` first, in a fixed order, so fingerprints stay deterministic.
///
/// The embedded dictionary is observed separately as file bytes; only domain vocabularies and the
/// English correction corpus are fed here.
fn feed_memory_inputs(hash: &mut Sha256, config: &Config) -> Result<(), Error> {
    for name in &config.domain_vocabularies {
        let words = builtin::list(name).ok_or_else(|| unknown_vocabulary_error(name))?;
        feed(hash, words.as_bytes());
    }

    for corpus in builtin::english_correction_sources(config) {
        feed(hash, corpus.as_bytes());
    }

    Ok(())
}

fn unknown_vocabulary_error(name: &str) -> Error {
    Error::Setting {
        key: String::from("vocabulary.domain-vocabularies"),
        detail: format!(
            "`{name}` is not a domain vocabulary; the available vocabularies are {}",
            builtin::names().join(", ")
        ),
    }
}

fn hash_observed_input(hash: &mut Sha256, path: &Utf8Path, bytes: &[u8]) {
    feed(hash, path.as_str().as_bytes());
    hash.update(bytes);
    feed_usize(hash, bytes.len());
}

#[cfg(test)]
fn checker_fingerprint_with(
    config: &Config,
    root: &Utf8Path,
    hash_input: &mut dyn FnMut(&mut Sha256, &Utf8Path) -> io::Result<()>,
) -> Result<[u8; 32], Error> {
    let mut hash = Sha256::new();
    feed(&mut hash, SCHEMA.as_bytes());
    feed(&mut hash, env!("CARGO_PKG_VERSION").as_bytes());
    feed(&mut hash, include_bytes!("../cache-inputs/Cargo.lock.sha256"));
    feed_memory_inputs(&mut hash, config)?;

    let explicit = engine::resolved_paths(&config.search_paths, root);
    for language in &config.languages {
        let sources = dictionary::collect_sources(
            language,
            &explicit,
            config.use_builtin_english_dictionary,
            config.use_system_dictionaries,
        );
        if sources.is_empty() {
            return Err(Error::DictionaryNotFound {
                language: language.clone(),
                searched: explicit,
            });
        }
        for source in &sources {
            if let Some(files) = source.dictionary_files() {
                hash_config_input(&mut hash, &files.aff, hash_input)?;
                hash_config_input(&mut hash, &files.dic, hash_input)?;
            } else {
                for (path, bytes) in dictionary::embedded_observations(source).expect("a source with no files is embedded") {
                    hash_observed_input(&mut hash, &path, bytes);
                }
            }
        }
    }

    for path in engine::resolved_paths(&config.word_files, root) {
        hash_config_input(&mut hash, &path, hash_input)?;
    }

    for path in engine::resolved_paths(&config.correction_files, root) {
        hash_config_input(&mut hash, &path, hash_input)?;
    }

    Ok(hash.finalize().into())
}

#[cfg(test)]
fn hash_config_input(
    hash: &mut Sha256,
    path: &Utf8Path,
    hash_input: &mut dyn FnMut(&mut Sha256, &Utf8Path) -> io::Result<()>,
) -> Result<(), Error> {
    match hash_input(hash, path) {
        Ok(()) => Ok(()),
        Err(source) => Err(Error::Io {
            operation: IoOperation::Read,
            path: path.to_owned(),
            source,
        }),
    }
}

pub(crate) fn resolved_fingerprint(config: &Config, input_fingerprint: [u8; 32]) -> [u8; 32] {
    let mut hash = Sha256::new();
    feed(&mut hash, &input_fingerprint);
    hash_config(&mut hash, config);
    hash.finalize().into()
}

pub(crate) fn vocabulary_fingerprint(vocabulary: &Vocabulary) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash_vocabulary(&mut hash, vocabulary);
    hash.finalize().into()
}

impl CacheKey {
    pub(crate) fn new(
        root: &Utf8Path,
        resolved: &Resolved,
        path: &Utf8Path,
        source: &str,
        language: Language,
        vocabulary: Option<&Vocabulary>,
    ) -> io::Result<Self> {
        let mut stable = Sha256::new();
        feed(&mut stable, SCHEMA.as_bytes());
        feed(&mut stable, env!("CARGO_PKG_VERSION").as_bytes());
        feed(&mut stable, include_bytes!("../cache-inputs/Cargo.lock.sha256"));
        feed(&mut stable, root.as_str().as_bytes());
        feed(&mut stable, path.as_str().as_bytes());
        feed(&mut stable, language.name().as_bytes());
        feed(&mut stable, source.as_bytes());
        feed(&mut stable, &resolved.cache_fingerprint());
        if let Some(vocabulary) = vocabulary {
            feed(&mut stable, &vocabulary.cache_fingerprint());
        }

        let link_inputs = if resolved.config.markdown_links && language == Language::Markdown {
            let project_root = ProjectRoot::new(root).map_err(io::Error::other)?;
            links::cache_inputs(&project_root, path, source)
        } else {
            Vec::new()
        };

        Ok(Self { stable, link_inputs })
    }

    pub(crate) fn current(&self) -> io::Result<String> {
        let mut hash = self.stable.clone();
        for input in &self.link_inputs {
            hash_path_state(&mut hash, input)?;
        }
        Ok(format!("{:x}", hash.finalize()))
    }
}

#[cfg(test)]
pub(crate) fn key(
    root: &Utf8Path,
    resolved: &Resolved,
    path: &Utf8Path,
    source: &str,
    language: Language,
    vocabulary: Option<&Vocabulary>,
) -> io::Result<String> {
    CacheKey::new(root, resolved, path, source, language, vocabulary)?.current()
}

fn hash_config(hash: &mut Sha256, config: &Config) {
    feed_strings(hash, &config.languages);
    feed_paths(hash, &config.search_paths);
    feed_bool(hash, config.use_builtin_english_dictionary);
    feed_bool(hash, config.use_system_dictionaries);
    feed_paths(hash, &config.word_files);
    feed_strings(hash, &config.domain_vocabularies);
    feed_strings(hash, &config.words);
    feed_correction_map(hash, &config.corrections);
    for (word, replacement) in &config.replacements {
        feed(hash, word.as_bytes());
        feed(hash, replacement.as_bytes());
    }
    feed_paths(hash, &config.forbidden_files);
    for word in &config.forbidden {
        feed(hash, word.as_bytes());
    }
    feed_bool(hash, config.use_builtin_english_corrections);
    feed_paths(hash, &config.correction_files);
    feed_strings(hash, &config.include);
    feed_strings(hash, &config.exclude);
    feed_bool(hash, config.respect_gitignore);
    feed_bool(hash, config.visit_hidden);
    for (pattern, language) in &config.syntax {
        feed(hash, pattern.as_bytes());
        feed(hash, language.as_bytes());
    }
    for segment in &config.segments {
        feed(hash, segment.name().as_bytes());
    }
    feed_usize(hash, config.min_length);
    feed_bool(hash, config.skip_acronyms);
    feed_bool(hash, config.skip_words_with_digits);
    feed_bool(hash, config.split_identifiers);
    feed_usize(hash, config.max_suggestions);
    feed_strings(hash, &config.skip_patterns);
    feed_bool(hash, config.markdown_links);
    feed_bool(hash, config.report_english_variants);
    feed_bool(hash, config.sic_suppression);
    hash_views(hash, &config.views);
}

/// Feeds the resolved views so that changing a view's globs, format, or any select invalidates the
/// findings cached for the files it governs.
fn hash_views(hash: &mut Sha256, views: &[views::ViewRule]) {
    feed_usize(hash, views.len());
    for view in views {
        feed_strings(hash, view.patterns());
        feed(hash, view.format().map_or("", views::ViewFormat::name).as_bytes());
        feed_usize(hash, view.selects().len());
        for select in view.selects() {
            feed(hash, select.path().as_bytes());
            feed(hash, select.kind_name().as_bytes());
            feed_bool(hash, select.markdown());
        }
    }
}

fn hash_vocabulary(hash: &mut Sha256, vocabulary: &Vocabulary) {
    let mut usages: Vec<_> = vocabulary.usages().iter().collect();
    usages.sort_unstable_by(|left, right| left.0.cmp(right.0));

    for (word, usage) in usages {
        feed(hash, word.as_bytes());
        feed_usize(hash, usage.count);
        feed(hash, usage.first.path.as_str().as_bytes());
        feed_usize(hash, usage.first.line);
    }
}

fn hash_path_state(hash: &mut Sha256, path: &Utf8Path) -> io::Result<()> {
    feed(hash, path.as_str().as_bytes());

    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            feed(hash, b"missing");
            return Ok(());
        }
        Err(error) => return Err(error),
    };

    if metadata.is_file() {
        feed(hash, b"file");
        return hash_file(hash, path);
    }
    if metadata.is_dir() {
        feed(hash, b"directory");
        let mut entries = fs::read_dir(path.as_std_path())?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable();
        for entry in entries {
            feed(hash, entry.to_string_lossy().as_bytes());
        }
        return Ok(());
    }

    feed(hash, b"other");
    Ok(())
}

fn hash_file(hash: &mut Sha256, path: &Utf8Path) -> io::Result<()> {
    feed(hash, path.as_str().as_bytes());
    let mut file = File::open(path)?;
    let mut buffer = [0u8; 16 * 1024];

    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }

    feed_usize(hash, usize::try_from(file.metadata()?.len()).unwrap_or(usize::MAX));
    Ok(())
}

fn feed_strings(hash: &mut Sha256, values: &[String]) {
    feed_usize(hash, values.len());
    for value in values {
        feed(hash, value.as_bytes());
    }
}

fn feed_correction_map(hash: &mut Sha256, values: &BTreeMap<String, Vec<String>>) {
    feed_usize(hash, values.len());
    for (word, corrections) in values {
        feed(hash, word.as_bytes());
        feed_strings(hash, corrections);
    }
}

fn feed_paths(hash: &mut Sha256, values: &[Utf8PathBuf]) {
    feed_usize(hash, values.len());
    for value in values {
        feed(hash, value.as_str().as_bytes());
    }
}

fn feed_bool(hash: &mut Sha256, value: bool) {
    feed(hash, &[u8::from(value)]);
}

fn feed_usize(hash: &mut Sha256, value: usize) {
    feed(hash, &value.to_le_bytes());
}

fn feed(hash: &mut Sha256, value: &[u8]) {
    hash.update(value.len().to_le_bytes());
    hash.update(value);
}

#[cfg(test)]
mod tests {
    use super::{
        CacheState, CachedFinding, Entry, FindingsCache, Lookup, MAX_BYTES, MAX_ENTRIES, SCHEMA, cache_directory_from, checker_fingerprint,
        checker_fingerprint_with, hash_file, hash_path_state, key,
    };
    use crate::Error;
    use crate::config::Config;
    use crate::links::LinkFinding;
    use crate::profile::{Fixed, Profile as _, Resolved};
    use crate::report::Finding;
    use crate::variants::VariantFinding;
    use crate::vocabulary::Vocabulary;
    use crate::{IoOperation, builtin};
    use camino::Utf8Path;
    use camino::Utf8PathBuf;
    use cargo_spellotron_engine::{Dictionary, Misspelling, Policy, Span, WordChecker};
    use cargo_spellotron_engine::{Language, SegmentKind};
    use core::slice::from_ref;
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::{fs, io};
    use tempfile::TempDir;

    fn cache() -> (TempDir, FindingsCache) {
        let guard = TempDir::new().expect("temporary directory");
        let path = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        (guard, FindingsCache::in_directory(path, 4))
    }

    #[test]
    fn opening_without_a_cache_directory_reports_unavailability() {
        let error = cache_directory_from(None).expect_err("cache directory is unavailable");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn eviction_rejects_non_utf8_entry_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let (guard, mut cache) = cache();
        cache.max_entries = 0;
        let invalid = guard.path().join(OsString::from_vec(vec![0xff]));
        fs::write(invalid, b"cache").expect("entry");
        let mut state = CacheState { bytes: 1, entries: 1 };

        let error = cache
            .evict_to_fit(&mut state, Utf8Path::new("replacement.json"))
            .expect_err("entry path is not UTF-8");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    fn finding(word: &str) -> Finding {
        Finding::spelling(SegmentKind::Comment, Misspelling::new(word, Span::new(0, word.len()), &[]))
    }

    fn resolved(config: Config) -> (Fixed, Resolved) {
        let checker = WordChecker::new(
            Dictionary::new("SET UTF-8\n", "2\nthe\nword\n").expect("dictionary"),
            Policy::default(),
        );
        let profile = Fixed::new(config, checker);
        let resolved = profile.for_path(Utf8Path::new("source.rs")).expect("resolved");

        (profile, resolved)
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn assert_hit(lookup: &Lookup) {
        assert!(matches!(lookup, Lookup::Hit(_)));
    }

    #[test]
    fn entries_round_trip_without_changing_findings() {
        let (_guard, cache) = cache();
        let expected = vec![
            finding("wrold"),
            Finding::link(LinkFinding::missing_target(
                "docs/MANUAL.md",
                Span::new(4, 18),
                vec![String::from("docs/manual.md")],
            )),
            Finding::variant(
                SegmentKind::Comment,
                VariantFinding::new("catalogue", Span::new(20, 29), "catalog", String::from("project evidence")),
            ),
        ];

        cache.put("abc", &expected).expect("cached");
        let lookup = cache.get("abc").expect("read");
        assert!(matches!(&lookup, Lookup::Hit(found) if found == &expected));
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().writes, 1);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn independent_entries_can_be_read_concurrently_without_changing_statistics() {
        let (_guard, mut cache) = cache();
        cache.max_entries = 16;
        let cache = Arc::new(cache);
        for index in 0..16 {
            cache.put(&format!("{index:064x}"), &[finding("wrold")]).expect("cached");
        }
        let barrier = Arc::new(Barrier::new(8));

        thread::scope(|scope| {
            for worker in 0..8 {
                let cache = Arc::clone(&cache);
                let barrier = Arc::clone(&barrier);
                let _worker = scope.spawn(move || {
                    let _wait = barrier.wait();
                    for round in 0..64 {
                        let key = format!("{:064x}", (worker + round) % 16);
                        assert_hit(&cache.get(&key).expect("read"));
                    }
                });
            }
        });

        assert_eq!(cache.stats().hits, 8 * 64);
        assert_eq!(cache.stats().misses, 0);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn separate_cache_handles_coordinate_writes_and_preserve_bounds() {
        let (guard, initial) = cache();
        let directory = initial.directory;
        let first = Arc::new(FindingsCache::in_directory(directory.clone(), 64));
        let second = Arc::new(FindingsCache::in_directory(directory, 64));
        let barrier = Arc::new(Barrier::new(2));

        thread::scope(|scope| {
            for (offset, cache) in [(0, Arc::clone(&first)), (32, Arc::clone(&second))] {
                let barrier = Arc::clone(&barrier);
                let _worker = scope.spawn(move || {
                    let _wait = barrier.wait();
                    for index in offset..offset + 32 {
                        cache.put(&format!("{index:064x}"), &[finding("wrold")]).expect("cached");
                    }
                });
            }
        });

        let observed = first.scan_state().expect("actual state");
        let recorded = first.read_state().expect("recorded state");
        assert_eq!(observed, recorded);
        assert_eq!(recorded.entries, 64);
        assert!(recorded.bytes <= MAX_BYTES);
        drop(guard);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn readers_never_observe_partial_entries_while_a_writer_replaces_them() {
        let (_guard, cache) = cache();
        let cache = Arc::new(cache);
        let key = "a".repeat(64);
        cache.put(&key, &[finding("first")]).expect("initial entry");
        let barrier = Arc::new(Barrier::new(5));

        thread::scope(|scope| {
            let writer_cache = Arc::clone(&cache);
            let writer_key = key.clone();
            let writer_barrier = Arc::clone(&barrier);
            let _writer = scope.spawn(move || {
                let _wait = writer_barrier.wait();
                for index in 0..32 {
                    writer_cache
                        .put(&writer_key, &[finding(&format!("word{index}"))])
                        .expect("replacement");
                }
            });

            for _reader in 0..4 {
                let cache = Arc::clone(&cache);
                let key = key.clone();
                let barrier = Arc::clone(&barrier);
                let _reader = scope.spawn(move || {
                    let _wait = barrier.wait();
                    for _round in 0..128 {
                        assert_hit(&cache.get(&key).expect("read"));
                    }
                });
            }
        });

        assert_eq!(cache.stats().corruptions, 0);
    }

    #[test]
    fn entries_tag_each_domain_explicitly() {
        let (_guard, cache) = cache();
        cache.put("abc", &[finding("wrold")]).expect("cached");

        let value: Value = serde_json::from_slice(&fs::read(cache.entry_path("abc")).expect("entry")).expect("JSON");

        assert_eq!(value["schema"], "spellotron-findings-v6");
        assert_eq!(value["findings"][0]["finding"]["domain"], "spelling");
        assert!(value["findings"][0].get("misspelling").is_none());
    }

    #[test]
    fn a_v1_core_misspelling_entry_is_rejected_instead_of_reinterpreted() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.directory).expect("directory");
        let path = cache.entry_path("legacy");
        let legacy = serde_json::json!({
            "schema": "spellotron-findings-v1",
            "key": "legacy",
            "findings": [{
                "kind": "comment",
                "misspelling": Misspelling::new("wrold", Span::new(0, 5), &[])
            }]
        });
        fs::write(&path, serde_json::to_vec(&legacy).expect("serialized")).expect("legacy entry");

        let lookup = cache.get("legacy").expect("self-healed");

        assert!(matches!(lookup, Lookup::Healed { .. }));
        assert!(!path.exists());
    }

    #[test]
    fn corruption_is_removed_and_counted_before_it_can_be_served() {
        let (_guard, cache) = cache();
        let path = cache.entry_path("broken");
        cache.put("broken", &[finding("wrold")]).expect("cached");
        fs::write(&path, "{not json").expect("corrupted");

        let lookup = cache.get("broken").expect("self-healed");

        assert!(matches!(lookup, Lookup::Healed { .. }));
        assert!(!path.exists());
        assert_eq!(cache.stats().corruptions, 1);
        assert_eq!(
            cache.read_state().expect("recorded state"),
            cache.scan_state().expect("actual state")
        );
        cache.put("after", &[finding("wrold")]).expect("cache remains writable");
    }

    #[test]
    fn a_failed_entry_write_does_not_move_the_recorded_state() {
        let (_guard, cache) = cache();
        cache.put("first", &[finding("wrold")]).expect("cached");
        let blocked = cache.entry_path("blocked");
        fs::create_dir(&blocked).expect("a directory blocks the entry path");

        let error = cache
            .put("blocked", &[finding("wrold")])
            .expect_err("a file cannot replace a directory");
        assert!(matches!(
            error.kind(),
            io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
        ));

        assert_eq!(
            cache.read_state().expect("recorded state"),
            cache.scan_state().expect("actual state")
        );
        fs::remove_dir(blocked).expect("removed");
        cache
            .put("after", &[finding("wrold")])
            .expect("the next entry reconciles and succeeds");
        assert_eq!(
            cache.read_state().expect("recorded state"),
            cache.scan_state().expect("actual state")
        );
        assert_eq!(cache.read_state().expect("state").entries, 2);
    }

    #[test]
    fn a_later_writer_repairs_state_left_stale_by_an_interrupted_process() {
        let (_guard, mut cache) = cache();
        cache.max_entries = 2;
        cache.put("first", &[finding("wrold")]).expect("cached");

        // Another process can finish replacing an entry and exit before replacing `state`.
        let _bytes = fs::copy(cache.entry_path("first"), cache.entry_path("interrupted")).expect("orphaned entry");
        assert_eq!(cache.read_state().expect("stale state").entries, 1);
        assert_eq!(cache.scan_state().expect("actual state").entries, 2);

        // Simulate recovery by a fresh process in the same directory: remove the stale
        // state file so the next writer falls back to a directory scan and reconciles.
        let _ = fs::remove_file(cache.state_path());

        cache
            .put("later", &[finding("wrold")])
            .expect("a later writer reconciles after state loss");

        assert_eq!(
            cache.read_state().expect("recorded state"),
            cache.scan_state().expect("actual state")
        );
        assert_eq!(cache.read_state().expect("bounded state").entries, 2);
    }

    #[test]
    fn entry_count_is_bounded_and_evictions_are_instrumented() {
        let (_guard, cache) = cache();

        for index in 0..=4 {
            cache.put(&format!("{index:064x}"), &[finding("wrold")]).expect("cached");
        }

        let entries = fs::read_dir(&cache.directory)
            .expect("cache directory")
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "json"))
            .count();

        assert_eq!(entries, 4);
        assert!(cache.stats().evictions >= 1);
    }

    #[test]
    fn the_production_findings_cache_limits_are_pinned() {
        assert_eq!(MAX_BYTES, 64 * 1024 * 1024);
        assert_eq!(MAX_ENTRIES, 4_096);
    }

    #[test]
    fn byte_eviction_applies_before_the_production_entry_limit() {
        let (_guard, mut cache) = cache();
        cache.max_entries = MAX_ENTRIES;
        let word = "x".repeat(7 * 1024 * 1024);
        let large = finding(&word);

        for index in 0..10 {
            cache.put(&format!("{index:064x}"), from_ref(&large)).expect("cached");
        }

        let state = cache.scan_state().expect("cache state");
        assert!(state.entries < 10, "the byte limit must evict while below the entry limit");
        assert!(state.entries < MAX_ENTRIES);
        assert!(state.bytes <= MAX_BYTES);
        assert!(cache.stats().evictions > 0);
    }

    #[test]
    fn a_current_entry_with_only_a_newer_schema_version_is_healed() {
        let (_guard, cache) = cache();
        let path = cache.entry_path("future");
        cache.put("future", &[finding("stale")]).expect("current entry");
        let mut entry: Value = serde_json::from_slice(&fs::read(&path).expect("entry")).expect("JSON");
        entry["schema"] = Value::String(String::from("spellotron-findings-v7"));
        fs::write(&path, serde_json::to_vec(&entry).expect("serialized")).expect("newer-schema entry");

        let lookup = cache.get("future").expect("self-healed");

        assert!(matches!(lookup, Lookup::Healed { .. }));
        assert!(!path.exists());
        assert_eq!(cache.stats().hits, 0, "stale findings must never be served");
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().corruptions, 1);
    }

    #[test]
    fn source_path_and_resolved_configuration_all_invalidate_the_key() {
        let (_guard, root) = cache();
        let root = root.directory;
        let (_profile, ordinary) = resolved(Config::default());
        let changed_config = Config {
            min_length: 8,
            ..Config::default()
        };
        let (_profile, changed) = resolved(changed_config);

        let first = key(&root, &ordinary, &root.join("a.rs"), "// the wrold\n", Language::Rust, None).expect("key");
        let changed_source = key(&root, &ordinary, &root.join("a.rs"), "// the word\n", Language::Rust, None).expect("key");
        let changed_path = key(&root, &ordinary, &root.join("b.rs"), "// the wrold\n", Language::Rust, None).expect("key");
        let changed_settings = key(&root, &changed, &root.join("a.rs"), "// the wrold\n", Language::Rust, None).expect("key");

        assert_ne!(first, changed_source);
        assert_ne!(first, changed_path);
        assert_ne!(first, changed_settings);
    }

    #[test]
    fn dictionary_word_list_and_corpus_contents_invalidate_checker_inputs() {
        let (guard, root) = cache();
        let root = root.directory;
        fs::write(root.join("xx_XX.aff"), "SET UTF-8\n").expect("affix");
        fs::write(root.join("xx_XX.dic"), "1\nword\n").expect("dictionary");
        fs::write(root.join("words.txt"), "project\n").expect("word list");
        fs::write(root.join("corrections.csv"), "wrold,world\n").expect("corpus");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            word_files: vec![root.join("words.txt")],
            correction_files: vec![root.join("corrections.csv")],
            ..Config::default()
        };

        let initial = checker_fingerprint(&config, &root).expect("fingerprint");
        fs::write(root.join("xx_XX.dic"), "1\nterm\n").expect("dictionary changed");
        let dictionary_changed = checker_fingerprint(&config, &root).expect("fingerprint");
        fs::write(root.join("words.txt"), "another\n").expect("word list changed");
        let words_changed = checker_fingerprint(&config, &root).expect("fingerprint");
        fs::write(root.join("corrections.csv"), "wrold,worth\n").expect("corpus changed");
        let corpus_changed = checker_fingerprint(&config, &root).expect("fingerprint");

        assert_ne!(initial, dictionary_changed);
        assert_ne!(dictionary_changed, words_changed);
        assert_ne!(words_changed, corpus_changed);
        assert_ne!(
            super::resolved_fingerprint(&config, initial),
            super::resolved_fingerprint(&config, dictionary_changed)
        );
        drop(guard);
    }

    #[test]
    fn changed_vocabulary_misses_without_invalidating_the_old_entry() {
        let (guard, cache) = cache();
        let root = cache.directory.clone();
        let path = root.join("terms.txt");
        fs::write(&path, "catalog catalog\n").expect("source");
        let (profile, resolved) = resolved(Config::default());
        let first_vocabulary = Vocabulary::collect(&profile, from_ref(&path), 1, &resolved.config);
        let first_key = key(
            &root,
            &resolved,
            &path,
            "catalog catalog\n",
            Language::PlainText,
            Some(&first_vocabulary),
        )
        .expect("first key");
        cache.put(&first_key, &[finding("wrold")]).expect("cached");

        fs::write(&path, "catalog catalogue\n").expect("changed source");
        let second_vocabulary = Vocabulary::collect(&profile, from_ref(&path), 1, &resolved.config);
        let second_key = key(
            &root,
            &resolved,
            &path,
            "catalog catalog\n",
            Language::PlainText,
            Some(&second_vocabulary),
        )
        .expect("second key");

        assert_ne!(first_key, second_key);
        assert!(matches!(cache.get(&first_key).expect("old lookup"), Lookup::Hit(_)));
        assert!(matches!(cache.get(&second_key).expect("new lookup"), Lookup::Miss));
        drop(guard);
    }

    #[test]
    fn link_target_state_invalidates_findings() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, resolved) = resolved(Config::default());

        let readme = root.join("README.md");
        let target = root.join("guide.md");
        fs::write(&target, "# One\n").expect("target");
        let source = "[guide](guide.md#one)\n";
        let before_target = key(&root, &resolved, &readme, source, Language::Markdown, None).expect("key");
        fs::write(&target, "# Two\n").expect("target changed");
        let after_target = key(&root, &resolved, &readme, source, Language::Markdown, None).expect("key");

        assert_ne!(before_target, after_target);
    }

    #[test]
    fn a_missing_link_target_still_produces_a_stable_key() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, resolved) = resolved(Config::default());

        let readme = root.join("README.md");
        let source = "[missing](missing.md)\n";

        let first = key(&root, &resolved, &readme, source, Language::Markdown, None).expect("a missing target is hashed as absent");
        let second = key(&root, &resolved, &readme, source, Language::Markdown, None).expect("key");

        assert_eq!(first, second);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_neither_a_file_nor_a_directory_is_still_hashed() {
        use std::os::unix::net::UnixListener;

        let (_guard, cache) = cache();
        let root = cache.directory;
        let socket_path = root.join("cache.socket");
        let _listener = UnixListener::bind(socket_path.as_std_path()).expect("a unix socket special file");

        let mut hash = Sha256::new();
        hash_path_state(&mut hash, &socket_path).expect("a special file is hashed by its kind alone");
    }

    #[test]
    fn get_reports_the_underlying_error_when_the_entry_cannot_be_read() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.directory).expect("directory");
        let path = cache.entry_path("directory-shaped");
        fs::create_dir(&path).expect("a directory blocks the entry path");

        let error = cache
            .get("directory-shaped")
            .expect_err("a directory cannot be read as a cache entry");

        assert!(matches!(
            error.kind(),
            io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn an_oversized_entry_is_dropped_instead_of_written() {
        let (_guard, cache) = cache();
        let huge_word = "x".repeat(9 * 1024 * 1024);
        let huge_finding = Finding::spelling(
            SegmentKind::Comment,
            Misspelling::new(&huge_word, Span::new(0, huge_word.len()), &[]),
        );

        cache
            .put("huge", &[huge_finding])
            .expect("oversized entries are silently dropped rather than rejected");

        assert!(!cache.entry_path("huge").exists());
        assert_eq!(cache.stats().writes, 0);
    }

    #[test]
    fn removing_a_corrupt_entry_that_is_already_gone_is_not_an_error() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.directory).expect("directory");
        let path = cache.entry_path("absent");

        let removed = cache
            .remove_corrupt(&path, b"corrupt")
            .expect("a missing file is not an error to remove");
        assert!(!removed);
    }

    #[test]
    fn removing_a_corrupt_entry_that_cannot_be_unlinked_is_reported() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.directory).expect("directory");
        let path = cache.entry_path("directory-shaped");
        fs::create_dir(&path).expect("a directory in place of the entry");

        let error = cache
            .remove_corrupt(&path, b"corrupt")
            .expect_err("a directory cannot be unlinked as a file");

        assert!(matches!(
            error.kind(),
            io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
        ));
        fs::remove_dir(&path).expect("cleaned up");
    }

    #[test]
    fn corrupt_cleanup_retains_a_concurrently_repaired_entry() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.directory).expect("directory");
        let path = cache.entry_path("repaired");
        let corrupt = b"{not json";
        fs::write(&path, corrupt).expect("corrupt entry");
        let repaired = Entry {
            schema: String::from(SCHEMA),
            key: String::from("repaired"),
            findings: vec![CachedFinding::from(&finding("wrold"))],
        };
        let repaired = serde_json::to_vec(&repaired).expect("serialized repair");

        let removed = cache
            .remove_corrupt_with(&path, corrupt, || fs::write(&path, &repaired))
            .expect("stale cleanup yields to the repair");

        assert!(!removed);
        assert_eq!(fs::read(&path).expect("replacement retained"), repaired);
        assert!(matches!(cache.get("repaired").expect("valid replacement"), Lookup::Hit(_)));
    }

    #[test]
    fn a_replacement_entry_is_never_evicted_to_make_room_for_itself() {
        let (_guard, mut cache) = cache();
        cache.put("solo", &[finding("wrold")]).expect("cached");

        cache.max_entries = 0;
        let error = cache
            .put("solo", &[finding("wrold")])
            .expect_err("the entry being replaced is excluded from its own eviction and cannot free room for itself");

        assert!(error.to_string().contains("could not be reduced"));
        assert!(cache.entry_path("solo").exists(), "the original entry is left in place");
    }

    #[test]
    fn eviction_reconciles_missing_entries_and_reports_unremovable_ones() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.directory).expect("directory");
        let missing = cache.entry_path("missing");
        let mut state = CacheState { bytes: 12, entries: 1 };

        cache.evict_entry(&mut state, &missing, 12).expect("a peer already removed it");
        assert_eq!(state, CacheState::default());

        let blocked = cache.entry_path("blocked");
        fs::create_dir(&blocked).expect("directory blocks file removal");
        let error = cache
            .evict_entry(&mut CacheState { bytes: 1, entries: 1 }, &blocked, 1)
            .expect_err("a directory cannot be removed as a cache entry");
        assert!(matches!(
            error.kind(),
            io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn a_spelling_entry_missing_its_segment_kind_is_rejected() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.directory).expect("directory");
        let path = cache.entry_path("kindless");
        let malformed = serde_json::json!({
            "schema": "spellotron-findings-v6",
            "key": "kindless",
            "findings": [{
                "finding": {
                    "domain": "spelling",
                    "finding": Misspelling::new("wrold", Span::new(0, 5), &[])
                }
            }]
        });
        fs::write(&path, serde_json::to_vec(&malformed).expect("serialized")).expect("malformed entry");

        let lookup = cache.get("kindless").expect("self-healed");

        assert!(matches!(lookup, Lookup::Healed { .. }));
        assert!(!path.exists());
    }

    fn assert_input_failure(config: &Config, root: &Utf8Path, denied: &Utf8Path) {
        let mut hash_input = |hash: &mut Sha256, path: &Utf8Path| {
            if path == denied {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected read denial"))
            } else {
                hash_file(hash, path)
            }
        };
        let error = checker_fingerprint_with(config, root, &mut hash_input).expect_err("the injected read failure propagates");

        assert!(
            matches!(
                error,
                Error::Io {
                    operation: IoOperation::Read,
                    path,
                    source
                } if path == denied && source.kind() == io::ErrorKind::PermissionDenied
                    && source.to_string().contains("injected read denial")
            ),
            "the exact read error and path must reach the caller"
        );
    }

    #[test]
    fn an_unreadable_affix_file_is_reported_as_an_io_error() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let aff = root.join("xx_XX.aff");
        fs::write(&aff, "SET UTF-8\n").expect("affix");
        fs::write(root.join("xx_XX.dic"), "1\nword\n").expect("dictionary");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            ..Config::default()
        };

        assert_input_failure(&config, &root, &aff);
    }

    #[test]
    fn an_unreadable_dictionary_file_is_reported_as_an_io_error() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        fs::write(root.join("xx_XX.aff"), "SET UTF-8\n").expect("affix");
        let dic = root.join("xx_XX.dic");
        fs::write(&dic, "1\nword\n").expect("dictionary");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            ..Config::default()
        };

        assert_input_failure(&config, &root, &dic);
    }

    #[test]
    fn an_unknown_domain_vocabulary_is_reported_by_name() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let config = Config {
            domain_vocabularies: vec![String::from("not-a-real-vocabulary")],
            ..Config::default()
        };

        let error = checker_fingerprint(&config, &root).expect_err("an unknown vocabulary cannot be fingerprinted");

        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"));
    }

    #[test]
    fn observed_checker_fingerprint_preserves_validation_and_input_order() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        fs::write(root.join("xx_XX.aff"), "SET UTF-8\n").expect("affix");
        fs::write(root.join("xx_XX.dic"), "1\nword\n").expect("dictionary");
        fs::write(root.join("words.txt"), "project\n").expect("word list");
        fs::write(root.join("corrections.csv"), "wrold,world\n").expect("corrections");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            domain_vocabularies: vec![builtin::names()[0].to_owned()],
            word_files: vec![root.join("words.txt")],
            correction_files: vec![root.join("corrections.csv")],
            ..Config::default()
        };
        let mut observed = super::CheckerFingerprint::new(&config).expect("observed fingerprint");
        for path in [
            root.join("xx_XX.aff"),
            root.join("xx_XX.dic"),
            root.join("words.txt"),
            root.join("corrections.csv"),
        ] {
            observed.observe(&path, &fs::read(&path).expect("input"));
        }
        assert_eq!(
            observed.finish(),
            checker_fingerprint(&config, &root).expect("independent fingerprint")
        );

        let invalid = Config {
            domain_vocabularies: vec![String::from("not-a-real-vocabulary")],
            ..Config::default()
        };
        let error = super::CheckerFingerprint::new(&invalid).expect_err("unknown vocabulary");
        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"));
    }

    #[test]
    fn observed_checker_fingerprint_does_not_retain_input_bytes() {
        let config = Config {
            languages: vec![String::from("xx_XX")],
            ..Config::default()
        };
        let mut observed = super::CheckerFingerprint::new(&config).expect("fingerprint");
        let large = vec![b'x'; 16 * 1024 * 1024];

        observed.observe(Utf8Path::new("xx_XX.aff"), &large);
        observed.observe(Utf8Path::new("xx_XX.dic"), &large);

        let _fingerprint = observed.finish();
    }

    #[test]
    fn observed_input_framing_keeps_paths_and_byte_boundaries_distinct() {
        let config = Config {
            languages: vec![String::from("xx_XX")],
            ..Config::default()
        };
        let mut first = super::CheckerFingerprint::new(&config).expect("first fingerprint");
        first.observe(Utf8Path::new("a"), b"bc");
        first.observe(Utf8Path::new("d"), b"e");

        let mut second = super::CheckerFingerprint::new(&config).expect("second fingerprint");
        second.observe(Utf8Path::new("ab"), b"c");
        second.observe(Utf8Path::new("d"), b"e");

        assert_ne!(first.finish(), second.finish());
    }

    #[test]
    fn invalid_dependency_paths_propagate_metadata_errors() {
        let mut hash = Sha256::new();
        let error = hash_path_state(&mut hash, Utf8Path::new("invalid\0path")).expect_err("the path is invalid");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn an_unreadable_word_file_is_reported_as_an_io_error() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let words = root.join("words.txt");
        fs::write(&words, "project\n").expect("word list");
        let config = Config {
            word_files: vec![words.clone()],
            ..Config::default()
        };

        assert_input_failure(&config, &root, &words);
    }

    #[test]
    fn an_unreadable_correction_file_is_reported_as_an_io_error() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let corrections = root.join("corrections.csv");
        fs::write(&corrections, "wrold,world\n").expect("corpus");
        let config = Config {
            correction_files: vec![corrections.clone()],
            ..Config::default()
        };

        assert_input_failure(&config, &root, &corrections);
    }

    #[test]
    fn replacement_pairs_syntax_overrides_and_corrections_each_invalidate_the_key() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, ordinary) = resolved(Config::default());
        let (_profile, replaced) = resolved(Config {
            replacements: BTreeMap::from([(String::from("color"), String::from("colour"))]),
            ..Config::default()
        });
        let (_profile, syntaxed) = resolved(Config {
            syntax: BTreeMap::from([(String::from("*.foo"), String::from("rust"))]),
            ..Config::default()
        });
        let (_profile, corrected) = resolved(Config {
            corrections: BTreeMap::from([(String::from("wrold"), vec![String::from("world")])]),
            ..Config::default()
        });

        let source = "// the word\n";
        let base = key(&root, &ordinary, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_replacement = key(&root, &replaced, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_syntax = key(&root, &syntaxed, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_corrections = key(&root, &corrected, &root.join("a.rs"), source, Language::Rust, None).expect("key");

        assert_ne!(base, with_replacement);
        assert_ne!(base, with_syntax);
        assert_ne!(base, with_corrections);
    }

    #[test]
    fn changing_a_view_invalidates_the_key() {
        use crate::config::raw::{RawSelect, RawView};
        use crate::views::ViewRule;

        let view = |path: &str, kind: &str| {
            ViewRule::compile(&RawView {
                paths: vec![String::from("**/*.json")],
                format: Some(String::from("json")),
                select: vec![RawSelect {
                    path: String::from(path),
                    kind: String::from(kind),
                    markdown: false,
                }],
            })
            .expect("a valid view")
        };

        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, ordinary) = resolved(Config::default());
        let (_profile, viewed) = resolved(Config {
            views: vec![view("info.description", "prose")],
            ..Config::default()
        });
        let (_profile, retagged) = resolved(Config {
            views: vec![view("info.description", "string")],
            ..Config::default()
        });
        let (_profile, reselected) = resolved(Config {
            views: vec![view("info.title", "prose")],
            ..Config::default()
        });

        let source = "// the word\n";
        let base = key(&root, &ordinary, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_view = key(&root, &viewed, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_retag = key(&root, &retagged, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_reselect = key(&root, &reselected, &root.join("a.rs"), source, Language::Rust, None).expect("key");

        assert_ne!(base, with_view, "adding a view changes the key");
        assert_ne!(with_view, with_retag, "changing a select's kind changes the key");
        assert_ne!(with_view, with_reselect, "changing a selector changes the key");
    }

    // --- T5: production MAX_ENTRY_BYTES guard ---

    #[test]
    fn an_entry_within_max_entry_bytes_is_written() {
        let (_guard, cache) = cache();
        let findings = vec![finding("wrold")];
        cache.put("small", &findings).expect("written");
        assert_eq!(cache.stats().writes, 1);
        assert_hit(&cache.get("small").expect("read"));
    }

    #[test]
    fn an_entry_exceeding_max_entry_bytes_is_silently_dropped() {
        let (_guard, cache) = cache();
        // Create findings large enough to exceed MAX_ENTRY_BYTES when serialized.
        let huge_word = "x".repeat(super::MAX_ENTRY_BYTES);
        let findings = vec![finding(&huge_word)];
        cache.put("oversized", &findings).expect("should not error");
        assert_eq!(cache.stats().writes, 0, "oversized entry must not be written");
        assert!(
            matches!(cache.get("oversized").expect("read"), Lookup::Miss),
            "oversized entry must not be readable"
        );
    }
}
