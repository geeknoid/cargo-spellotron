use crate::Error;
use crate::{IoOperation, install};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::Dictionary;
#[cfg(test)]
use core::sync::atomic::{AtomicUsize, Ordering};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

/// The pair of files a Hunspell dictionary is distributed as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DictionaryFiles {
    /// The affix file, which holds the rules.
    pub aff: Utf8PathBuf,

    /// The dictionary file, which holds the stems.
    pub dic: Utf8PathBuf,
}

/// Where a loaded dictionary came from, in the order sources are consulted for one language.
///
/// The order is deliberate and is what makes a default run reproducible: a project's own explicit
/// paths first, the dictionary the binary carries next, and only then whatever the host happens to
/// have installed. A run that names nothing therefore reads exactly one dictionary — the embedded
/// one — and gets the same verdict on every machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// A directory the project named through `dictionary.search-paths` or `--search-path`.
    Explicit,

    /// The dictionary that ships inside the binary.
    Embedded,

    /// A user or operating-system directory discovered automatically.
    Automatic,
}

/// One dictionary to load for a language, with where it came from.
#[derive(Debug, Clone)]
pub(crate) struct Source {
    origin: Origin,
    language: String,
    kind: SourceKind,
}

/// The contents of a [`Source`]: a pair of files, or the strings baked into the binary.
#[derive(Debug, Clone)]
enum SourceKind {
    /// A `.aff`/`.dic` pair on disk.
    Files(DictionaryFiles),

    /// The bundled pair, held as its embedded strings and parsed directly from them.
    Embedded {
        language: &'static str,
        aff: &'static str,
        dic: &'static str,
    },
}

impl Source {
    fn files(origin: Origin, language: &str, files: DictionaryFiles) -> Self {
        Self {
            origin,
            language: language.to_owned(),
            kind: SourceKind::Files(files),
        }
    }

    fn embedded(language: &'static str, aff: &'static str, dic: &'static str) -> Self {
        Self {
            origin: Origin::Embedded,
            language: language.to_owned(),
            kind: SourceKind::Embedded { language, aff, dic },
        }
    }

    /// Where this source came from.
    pub(crate) const fn origin(&self) -> Origin {
        self.origin
    }

    /// The files this source is loaded from, or `None` for the embedded dictionary.
    #[cfg(test)]
    pub(crate) const fn dictionary_files(&self) -> Option<&DictionaryFiles> {
        match &self.kind {
            SourceKind::Files(files) => Some(files),
            SourceKind::Embedded { .. } => None,
        }
    }

    /// A label for this source, as `spellotron dict` reports it.
    pub(crate) fn describe(&self) -> String {
        match &self.kind {
            SourceKind::Files(files) => format!("{} + {}", files.aff, files.dic),
            SourceKind::Embedded { .. } => String::from("bundled (embedded)"),
        }
    }
}

/// The directories dictionaries are discovered in automatically, in the order they are tried.
///
/// These are consulted only when `dictionary.use-system-dictionaries` is on. They hold data files
/// only — a `.aff` and a `.dic` are text — so reading them costs nothing in the way of a native
/// dependency.
#[must_use]
pub(crate) fn automatic_paths() -> Vec<Utf8PathBuf> {
    automatic_paths_from(dirs::data_dir(), dirs::home_dir())
}

fn automatic_paths_from(data_dir: Option<PathBuf>, home_dir: Option<PathBuf>) -> Vec<Utf8PathBuf> {
    let mut paths: Vec<Utf8PathBuf> = Vec::new();

    if let Some(data) = data_dir
        && let Ok(data) = Utf8PathBuf::from_path_buf(data)
    {
        paths.push(data.join("spellotron").join("dictionaries"));
    }

    for path in [
        "/usr/share/hunspell",
        "/usr/share/myspell",
        "/usr/share/myspell/dicts",
        "/usr/local/share/hunspell",
        "/Library/Spelling",
    ] {
        paths.push(Utf8PathBuf::from(path));
    }

    if let Some(home) = home_dir
        && let Ok(home) = Utf8PathBuf::from_path_buf(home)
    {
        paths.push(home.join("Library").join("Spelling"));
    }

    paths
}

/// The dictionaries that ship inside the binary, by language.
///
/// One language, because a spell checker that reports nothing until its user has found and
/// installed a Hunspell dictionary has failed at the only moment that matters, and because the
/// second language would double the size of a binary that most users need one of. Everything else
/// is installed the ordinary way and found through the search paths.
///
/// The files are SCOWL's, under the license kept beside them. They are parsed directly from these
/// strings — never written to disk and read back — so that an unconfigured run reads exactly the
/// dictionary the binary carries and nothing the host happens to hold.
const BUNDLED: &[(&str, &str, &str)] = &[(
    "en_US",
    include_str!("../dictionaries/en_US/en_US.aff"),
    include_str!("../dictionaries/en_US/en_US.dic"),
)];

/// Whether `language` is one the binary carries a dictionary for. For tests.
#[cfg(test)]
#[must_use]
pub(crate) fn is_bundled(language: &str) -> bool {
    BUNDLED.iter().any(|&(bundled, _aff, _dic)| bundled == language)
}

/// The embedded pair for `language`, if the binary carries one.
fn bundled_pair(language: &str) -> Option<(&'static str, &'static str, &'static str)> {
    BUNDLED
        .iter()
        .find(|&&(bundled, _aff, _dic)| bundled == language)
        .map(|&(bundled, aff, dic)| (bundled, aff, dic))
}

/// Every source to load for `language`, in the order they are consulted.
///
/// Explicit paths come first and are always consulted; the embedded dictionary next, when the
/// binary carries one and it is enabled; automatically discovered dictionaries last, and only when
/// system discovery is enabled. Every matching `.aff`/`.dic` pair in each directory contributes,
/// rather than only the first, so that deliberately installed dictionaries add to one another
/// rather than shadowing each other. Aliases that canonicalize to the same files are dropped here;
/// pairs with identical contents are dropped when they are read.
#[must_use]
pub(crate) fn collect_sources(language: &str, explicit: &[Utf8PathBuf], use_builtin_english: bool, use_system: bool) -> Vec<Source> {
    let mut sources: Vec<Source> = Vec::new();
    let mut seen: Vec<(Utf8PathBuf, Utf8PathBuf)> = Vec::new();

    for directory in explicit {
        if let Some(files) = pair_in(directory, language)
            && is_new_identity(&mut seen, &files)
        {
            sources.push(Source::files(Origin::Explicit, language, files));
        }
    }

    if use_builtin_english && let Some((bundled, aff, dic)) = bundled_pair(language) {
        sources.push(Source::embedded(bundled, aff, dic));
    }

    if use_system {
        for directory in automatic_paths() {
            if let Some(files) = pair_in(&directory, language)
                && is_new_identity(&mut seen, &files)
            {
                sources.push(Source::files(Origin::Automatic, language, files));
            }
        }
    }

    sources
}

/// The `.aff`/`.dic` pair for `language` in `directory`, if both are present.
///
/// Checks for a spellotron generation manifest first, so that generation-managed installs are
/// read from the active generation directory. Falls back to direct `{language}.aff` /
/// `{language}.dic` files for system dictionaries and pre-generation installs.
fn pair_in(directory: &Utf8Path, language: &str) -> Option<DictionaryFiles> {
    if let Some((aff, dic)) = install::resolve_pair(directory, language) {
        return Some(DictionaryFiles { aff, dic });
    }

    None
}

/// The canonical identity of a pair, for spotting the same files reached by two paths.
///
/// Falls back to the written path when a file cannot be canonicalized, so a pair that has just
/// vanished is still compared by something rather than silently merged with another.
fn identity(files: &DictionaryFiles) -> (Utf8PathBuf, Utf8PathBuf) {
    let canonical = |path: &Utf8Path| path.canonicalize_utf8().unwrap_or_else(|_error| path.to_owned());

    (canonical(&files.aff), canonical(&files.dic))
}

/// Records `files` as seen, returning whether it was new.
fn is_new_identity(seen: &mut Vec<(Utf8PathBuf, Utf8PathBuf)>, files: &DictionaryFiles) -> bool {
    let identity = identity(files);
    if seen.contains(&identity) {
        return false;
    }
    seen.push(identity);

    true
}

/// The directories that were searched for `language`, for a not-found error.
pub(crate) fn searched_directories(explicit: &[Utf8PathBuf], use_system: bool) -> Vec<Utf8PathBuf> {
    let mut searched = explicit.to_vec();
    if use_system {
        searched.extend(automatic_paths());
    }

    searched
}

/// Finds the dictionary for `language` in `paths`. For tests.
#[cfg(test)]
pub(crate) fn locate(language: &str, paths: &[Utf8PathBuf]) -> Result<DictionaryFiles, Error> {
    for directory in paths {
        if let Some(files) = pair_in(directory, language) {
            return Ok(files);
        }
    }

    Err(Error::DictionaryNotFound {
        language: language.to_owned(),
        searched: paths.to_vec(),
    })
}

/// Loads a dictionary from disk. For tests, which pin down loading one pair at a time.
#[cfg(test)]
pub(crate) fn load(files: &DictionaryFiles) -> Result<Dictionary, Error> {
    let aff = read(&files.aff)?;
    let dic = read(&files.dic)?;

    Ok(Dictionary::new(&aff, &dic)?)
}

/// The synthetic paths and bytes the embedded dictionary is observed as, if `source` is embedded.
///
/// For the reference fingerprint computation, which rebuilds the observation stream by hand and
/// has no file to read for the bundled dictionary.
#[cfg(test)]
pub(crate) fn embedded_observations(source: &Source) -> Option<[(Utf8PathBuf, &'static [u8]); 2]> {
    match &source.kind {
        SourceKind::Embedded { language, aff, dic } => Some([
            (embedded_path(language, "aff"), aff.as_bytes()),
            (embedded_path(language, "dic"), dic.as_bytes()),
        ]),
        SourceKind::Files(_) => None,
    }
}

/// How many distinct dictionary sets are remembered.
///
/// A run has one set for almost every project, and a handful at the very most: one per distinct
/// `dictionary.language` list across the configuration layers. The limit exists so that a
/// pathological configuration cannot grow the cache without bound, not because four is expected to
/// be reached.
const CACHE_LIMIT: usize = 4;

/// The dictionary sets parsed so far in this process, most recently parsed last.
///
/// `spellbook` 0.4.2 exposes only text-parsing constructors for a dictionary and no serialized
/// parsed form. This cache therefore stops at the safe public API boundary: parsed tables are
/// shared through `cargo_spellotron_engine::Dictionary` inside this process, and are never reconstructed
/// from private layouts or memory images.
static PARSED: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Vec::new()));
#[cfg(test)]
static OBSERVED_PARSE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// The dictionary sets remembered, each with the state of the files it was parsed from.
type Cache = Vec<(CacheKey, Dictionary)>;
type DictionaryParser<'a> = dyn FnMut(&[LoadedPair]) -> Result<Dictionary, Error> + 'a;

/// One dictionary pair read for loading: its `.aff` and `.dic` text and the language that names it.
///
/// The language travels with the text so the parsed dictionary can label each source, which is
/// what lets a word list pin an ambiguous model word to one language.
#[derive(Debug, Clone)]
pub(crate) struct LoadedPair {
    aff: String,
    dic: String,
    language: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CacheKey {
    Stamps(Vec<SourceStamp>),
    Contents([u8; 32]),
}

/// What a source was when it was read: enough to notice that it has since changed.
///
/// For a file, its path, length and modification time rather than a hash of the contents, because
/// the point is to save the ~25 ms it takes to parse `en_US`, and hashing a megabyte to decide
/// whether to skip parsing it gives most of that back. The trade is the usual one every build tool
/// makes: an edit that preserves both the length and the timestamp is not noticed. The embedded
/// dictionary cannot change under a running process, so its identity is its language and lengths.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SourceStamp {
    File(Utf8PathBuf, u64, SystemTime),
    Embedded(&'static str, usize, usize),
}

/// Loads every source into one dictionary, in order, reusing an earlier parse.
///
/// Building a checker is dear and a run builds one per distinct configuration, so a project with
/// override blocks parses the same `en_US` several times over. The parse is kept and cloned
/// instead, which costs well under a millisecond against the tens of milliseconds a parse costs.
///
/// # Errors
///
/// Fails if any file cannot be read or parsed, or if no source was given. A stale or unusable
/// cache is not an error: it is simply not used, and the dictionary is parsed as though nothing
/// had been remembered.
pub(crate) fn load_all(sources: &[Source]) -> Result<Dictionary, Error> {
    if sources.is_empty() {
        return Err(empty_dictionary_error());
    }

    let stamps = stamps(sources);

    if let Some(stamps) = &stamps
        && let Some(cached) = remembered(&CacheKey::Stamps(stamps.clone()))
    {
        return Ok(cached);
    }

    let texts = read_sources(sources, &mut |_path, _bytes| {})?;
    let loaded = parse_all(&texts)?;

    remember_stamped(stamps, &loaded);

    Ok(loaded)
}

fn remember_stamped(stamps: Option<Vec<SourceStamp>>, dictionary: &Dictionary) {
    if let Some(stamps) = stamps {
        remember(CacheKey::Stamps(stamps), dictionary);
    }
}

/// Loads and observes every source from the exact bytes used to parse it.
///
/// The content key is calculated from the deduplicated texts, so a file replacement between
/// metadata checks and reads cannot associate a parse with the wrong fingerprint, and the embedded
/// dictionary is identified by its own bytes rather than by a file it was unpacked to.
pub(crate) fn load_all_observed(sources: &[Source], observe: &mut dyn FnMut(&Utf8Path, &[u8])) -> Result<Dictionary, Error> {
    load_all_observed_in(&PARSED, sources, observe, &mut |texts| {
        #[cfg(test)]
        {
            let _previous = OBSERVED_PARSE_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        parse_all(texts)
    })
}

fn load_all_observed_in(
    parsed: &Mutex<Cache>,
    sources: &[Source],
    observe: &mut dyn FnMut(&Utf8Path, &[u8]),
    parse: &mut DictionaryParser<'_>,
) -> Result<Dictionary, Error> {
    if sources.is_empty() {
        return Err(empty_dictionary_error());
    }

    let (texts, digest) = read_sources_with_digest(sources, observe)?;
    if texts.is_empty() {
        return Err(empty_dictionary_error());
    }

    let key = CacheKey::Contents(digest);

    if let Some(cached) = remembered_in(parsed, &key) {
        return Ok(cached);
    }

    let loaded = parse(&texts)?;
    remember_in(parsed, key, &loaded);

    Ok(loaded)
}

/// Reads every source's text in order, firing `observe` for each input actually consumed and
/// dropping duplicates.
fn read_sources(sources: &[Source], observe: &mut dyn FnMut(&Utf8Path, &[u8])) -> Result<Vec<LoadedPair>, Error> {
    read_sources_with_digest(sources, observe).map(|(texts, _digest)| texts)
}

/// Reads every source's text in order, firing `observe` for each input actually consumed,
/// dropping duplicates, and computing the parse-cache digest in the same pass.
///
/// Hashing the same bytes in read order preserves the cache key without a second traversal.
fn read_sources_with_digest(sources: &[Source], observe: &mut dyn FnMut(&Utf8Path, &[u8])) -> Result<(Vec<LoadedPair>, [u8; 32]), Error> {
    let mut texts: Vec<LoadedPair> = Vec::with_capacity(sources.len());
    let mut seen_paths: Vec<(Utf8PathBuf, Utf8PathBuf)> = Vec::new();
    let mut seen_contents: Vec<[u8; 32]> = Vec::new();
    let mut cache_hash = Sha256::new();

    for source in sources {
        match &source.kind {
            SourceKind::Files(files) => {
                if !is_new_identity(&mut seen_paths, files) {
                    continue;
                }

                let aff = observed_read(&files.aff, observe)?;
                let dic = observed_read(&files.dic, observe)?;

                if is_new_content(&mut seen_contents, &aff, &dic) {
                    let aff_text = into_text(&files.aff, aff)?;
                    let dic_text = into_text(&files.dic, dic)?;
                    hash_dictionary_input(&mut cache_hash, source.language.as_bytes());
                    hash_dictionary_input(&mut cache_hash, aff_text.as_bytes());
                    hash_dictionary_input(&mut cache_hash, dic_text.as_bytes());
                    texts.push(LoadedPair {
                        aff: aff_text,
                        dic: dic_text,
                        language: source.language.clone(),
                    });
                }
            }
            SourceKind::Embedded { language, aff, dic } => {
                observe(&embedded_path(language, "aff"), aff.as_bytes());
                observe(&embedded_path(language, "dic"), dic.as_bytes());

                if is_new_content(&mut seen_contents, aff.as_bytes(), dic.as_bytes()) {
                    hash_dictionary_input(&mut cache_hash, language.as_bytes());
                    hash_dictionary_input(&mut cache_hash, aff.as_bytes());
                    hash_dictionary_input(&mut cache_hash, dic.as_bytes());
                    texts.push(LoadedPair {
                        aff: (*aff).to_owned(),
                        dic: (*dic).to_owned(),
                        language: source.language.clone(),
                    });
                }
            }
        }
    }

    // Prepend the count so that [A] and [A, ""] produce different digests.
    let mut final_hash = Sha256::new();
    final_hash.update(texts.len().to_le_bytes());
    final_hash.update(cache_hash.finalize());
    let digest: [u8; 32] = final_hash.finalize().into();

    Ok((texts, digest))
}

/// A stable synthetic path naming the embedded dictionary's affix or dictionary bytes.
fn embedded_path(language: &str, extension: &str) -> Utf8PathBuf {
    Utf8PathBuf::from(format!("<bundled:{language}.{extension}>"))
}

/// Whether the pair's contents are new, recording their digest when they are.
fn is_new_content(seen: &mut Vec<[u8; 32]>, aff: &[u8], dic: &[u8]) -> bool {
    let mut hash = Sha256::new();
    hash_dictionary_input(&mut hash, aff);
    hash_dictionary_input(&mut hash, dic);
    let digest: [u8; 32] = hash.finalize().into();

    if seen.contains(&digest) {
        return false;
    }
    seen.push(digest);

    true
}

fn empty_dictionary_error() -> Error {
    Error::Setting {
        key: String::from("dictionary.language"),
        detail: String::from("at least one language is required"),
    }
}

fn parse_all(pairs: &[LoadedPair]) -> Result<Dictionary, Error> {
    let mut pairs = pairs.iter();
    let first = pairs.next().expect("observed loading rejects an empty dictionary set");
    let mut loaded = Dictionary::new_labeled(&first.aff, &first.dic, &first.language)?;
    for pair in pairs {
        loaded = loaded.and_labeled(&pair.aff, &pair.dic, &pair.language)?;
    }

    Ok(loaded)
}

fn observed_read(path: &Utf8Path, observe: &mut dyn FnMut(&Utf8Path, &[u8])) -> Result<Vec<u8>, Error> {
    let bytes = fs::read(path).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source,
    })?;
    observe(path, &bytes);

    Ok(bytes)
}

fn into_text(path: &Utf8Path, bytes: Vec<u8>) -> Result<String, Error> {
    String::from_utf8(bytes).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source: io::Error::new(io::ErrorKind::InvalidData, source),
    })
}

fn hash_dictionary_input(hash: &mut Sha256, bytes: &[u8]) {
    hash.update(bytes.len().to_le_bytes());
    hash.update(bytes);
}

/// The parse remembered for `key`, if one is present.
fn remembered(key: &CacheKey) -> Option<Dictionary> {
    remembered_in(&PARSED, key)
}

/// As [`remembered`], against a named cache, so that a test can bring its own.
fn remembered_in(parsed: &Mutex<Cache>, key: &CacheKey) -> Option<Dictionary> {
    let cache = parsed.lock().ok()?;

    cache.iter().find(|(found, _)| found == key).map(|(_, value)| value.clone())
}

/// Remembers `dictionary` as the parse of `key`, forgetting the oldest set if the cache is full.
fn remember(key: CacheKey, dictionary: &Dictionary) {
    remember_in(&PARSED, key, dictionary);
}

/// As [`remember`], against a named cache, so that a test can bring its own.
fn remember_in(parsed: &Mutex<Cache>, key: CacheKey, dictionary: &Dictionary) {
    let Ok(mut cache) = parsed.lock() else {
        return;
    };

    // The same set can already be present: two threads that missed the cache together both parsed,
    // and both are about to record what they parsed.
    cache.retain(|(found, _)| found != &key);

    if cache.len() >= CACHE_LIMIT {
        let _ignored = cache.remove(0);
    }

    cache.push((key, dictionary.clone()));
}

/// What every source in `sources` is right now, or `None` if any file cannot be stamped.
///
/// All or nothing, because a key that covers only the files the file system was forthcoming about
/// would match a set whose unstamped half has changed. The embedded dictionary cannot change
/// under a running process, so it contributes a fixed marker rather than a file stamp.
fn stamps(sources: &[Source]) -> Option<Vec<SourceStamp>> {
    let mut stamps = Vec::with_capacity(sources.len() * 2);

    for source in sources {
        match &source.kind {
            SourceKind::Files(files) => {
                for path in [&files.aff, &files.dic] {
                    let metadata = fs::metadata(path).ok()?;
                    stamps.push(SourceStamp::File(path.clone(), metadata.len(), metadata.modified().ok()?));
                }
            }
            SourceKind::Embedded { language, aff, dic } => {
                stamps.push(SourceStamp::Embedded(language, aff.len(), dic.len()));
            }
        }
    }

    Some(stamps)
}

/// Whether the current parse of `sources` is remembered. For tests: the cache is otherwise
/// invisible, which is exactly what makes it worth pinning down.
#[cfg(test)]
fn is_cached(sources: &[Source]) -> bool {
    stamps(sources).is_some_and(|stamps| remembered(&CacheKey::Stamps(stamps)).is_some())
}

/// Like [`load_all`], but against a caller-provided local cache instead of the process-global
/// `PARSED` cache, and with a counting parser callback. This lets tests observe cache-reuse
/// behavior deterministically without interference from concurrent tests.
#[cfg(test)]
fn load_all_in(parsed: &Mutex<Cache>, sources: &[Source], parse_count: &AtomicUsize) -> Result<Dictionary, Error> {
    if sources.is_empty() {
        return Err(empty_dictionary_error());
    }

    let stamps_val = stamps(sources);

    if let Some(ref stamps_ref) = stamps_val
        && let Some(cached) = remembered_in(parsed, &CacheKey::Stamps(stamps_ref.clone()))
    {
        return Ok(cached);
    }

    let texts = read_sources(sources, &mut |_path, _bytes| {})?;
    let _previous = parse_count.fetch_add(1, Ordering::Relaxed);
    let loaded = parse_all(&texts)?;

    if let Some(stamps_ref) = stamps_val {
        remember_in(parsed, CacheKey::Stamps(stamps_ref), &loaded);
    }

    Ok(loaded)
}

/// Reads a file, naming it if that fails. For tests, which load one pair at a time.
#[cfg(test)]
fn read(path: &Utf8Path) -> Result<String, Error> {
    fs::read_to_string(path).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        CACHE_LIMIT, Cache, CacheKey, DictionaryFiles, Origin, Source, automatic_paths_from, collect_sources, is_bundled, is_cached, load,
        load_all, load_all_observed_in, locate, remember_in, remember_stamped, remembered_in, stamps,
    };
    use crate::Error;
    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::Dictionary;
    use core::cell::Cell;
    use core::slice::from_ref;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier, Mutex};
    use std::thread;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "2\nhello\nworld\n";

    fn dictionary_in(directory: &Utf8PathBuf, language: &str) -> DictionaryFiles {
        let files = DictionaryFiles {
            aff: directory.join(format!("{language}.aff")),
            dic: directory.join(format!("{language}.dic")),
        };

        fs::write(&files.aff, AFF).expect("written");
        fs::write(&files.dic, DIC).expect("written");

        files
    }

    fn temp() -> (TempDir, Utf8PathBuf) {
        let directory = TempDir::new().expect("a temporary directory");
        let path = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("a UTF-8 path");

        (directory, path)
    }

    fn file_source(files: DictionaryFiles) -> Source {
        Source::files(Origin::Explicit, "en_US", files)
    }

    fn file_sources(files: &[DictionaryFiles]) -> Vec<Source> {
        files.iter().cloned().map(file_source).collect()
    }

    fn ignore_observation(_path: &Utf8Path, _bytes: &[u8]) {}

    // --- locating a pair on disk -------------------------------------------------------------

    #[test]
    fn a_dictionary_is_found_where_it_was_put() {
        let (_guard, root) = temp();
        let expected = dictionary_in(&root, "en_US");

        assert_eq!(locate("en_US", &[root]).expect("found"), expected);
    }

    #[test]
    fn the_first_directory_holding_the_dictionary_wins() {
        let (_first_guard, first) = temp();
        let (_second_guard, second) = temp();
        let expected = dictionary_in(&first, "en_US");
        let _ = dictionary_in(&second, "en_US");

        assert_eq!(locate("en_US", &[first, second]).expect("found"), expected);
    }

    #[test]
    fn a_directory_with_only_half_the_pair_is_not_a_dictionary() {
        let (_guard, root) = temp();
        fs::write(root.join("en_US.aff"), AFF).expect("written");

        let error = locate("en_US", &[root]).expect_err("half a dictionary is not one");

        assert!(matches!(error, Error::DictionaryNotFound { .. }));
    }

    #[test]
    fn a_missing_dictionary_reports_every_directory_that_was_tried() {
        let (_guard, root) = temp();
        let searched = vec![root.join("one"), root.join("two")];

        let error = locate("en_US", &searched).expect_err("nothing to find");

        let missing = matches!(
            &error,
            Error::DictionaryNotFound { language, searched: tried } if language == "en_US" && *tried == searched
        );
        assert!(missing, "{error}");
    }

    #[test]
    fn a_located_dictionary_loads_and_answers_questions() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");

        let dictionary = load(&files).expect("loads");

        assert!(dictionary.check("hello"));
        assert!(!dictionary.check("wrold"));
    }

    #[test]
    fn a_malformed_dictionary_is_reported_rather_than_panicking() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        fs::write(&files.dic, "not a word count\n").expect("written");

        let error = load(&files).expect_err("malformed");

        assert!(matches!(error, Error::Engine(_)));
    }

    #[test]
    fn a_dictionary_that_vanished_between_locating_and_loading_is_reported_by_name() {
        let (_guard, root) = temp();
        let files = DictionaryFiles {
            aff: root.join("gone.aff"),
            dic: root.join("gone.dic"),
        };

        let error = load(&files).expect_err("nothing there");

        assert!(error.to_string().contains("gone.aff"), "{error}");
    }

    // --- collecting the sources for a language -----------------------------------------------

    #[test]
    fn sources_are_ordered_explicit_then_embedded_then_automatic() {
        // A run that names an explicit dictionary, keeps the built-in one, and opts into system
        // discovery loads all three, in that order, so the report and the union are predictable.
        let (_guard, root) = temp();
        let _explicit = dictionary_in(&root, "en_US");

        let sources = collect_sources("en_US", from_ref(&root), true, false);

        assert_eq!(sources.len(), 2, "explicit and embedded, with system discovery off");
        assert_eq!(sources[0].origin(), Origin::Explicit);
        assert_eq!(sources[1].origin(), Origin::Embedded);
        assert_eq!(sources[1].describe(), "bundled (embedded)");
    }

    #[test]
    fn the_embedded_dictionary_is_dropped_when_it_is_turned_off() {
        let sources = collect_sources("en_US", &[], false, false);

        assert!(sources.is_empty(), "no explicit path, no embedded, no system discovery");
    }

    #[test]
    fn an_unconfigured_english_run_reads_only_the_embedded_dictionary() {
        let sources = collect_sources("en_US", &[], true, false);

        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].origin(), Origin::Embedded);
        assert!(load_all(&sources).expect("loads").check("dictionary"));
    }

    #[test]
    fn a_non_english_language_has_no_source_unless_one_is_provided() {
        assert!(
            collect_sources("de_DE", &[], true, false).is_empty(),
            "nothing is bundled for German"
        );

        let (_guard, root) = temp();
        let _german = dictionary_in(&root, "de_DE");
        let sources = collect_sources("de_DE", from_ref(&root), true, false);

        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].origin(), Origin::Explicit);
    }

    #[test]
    fn explicit_paths_are_active_even_when_system_discovery_is_off() {
        let (_guard, root) = temp();
        let _explicit = dictionary_in(&root, "en_US");

        let sources = collect_sources("en_US", from_ref(&root), false, false);

        assert_eq!(sources.len(), 1, "the explicit path is loaded with the embedded dictionary off");
        assert_eq!(sources[0].origin(), Origin::Explicit);
    }

    #[test]
    fn every_matching_pair_in_the_explicit_paths_is_loaded_not_only_the_first() {
        let (_first_guard, first) = temp();
        let (_second_guard, second) = temp();
        let one = dictionary_in(&first, "en_US");
        fs::write(&one.dic, "1\nalpha\n").expect("written");
        let two = dictionary_in(&second, "en_US");
        fs::write(&two.dic, "1\nbeta\n").expect("written");

        let sources = collect_sources("en_US", &[first, second], false, false);

        assert_eq!(sources.len(), 2, "both explicit directories contribute");
        let loaded = load_all(&sources).expect("loads");
        assert!(loaded.check("alpha"));
        assert!(loaded.check("beta"), "the union spans every explicit pair");
    }

    #[test]
    fn an_explicit_path_listed_twice_is_loaded_once() {
        let (_guard, root) = temp();
        let _files = dictionary_in(&root, "en_US");

        let sources = collect_sources("en_US", &[root.clone(), root], false, false);

        assert_eq!(sources.len(), 1, "the same directory named twice is one source");
    }

    // --- loading and reusing a parse ---------------------------------------------------------

    #[test]
    fn a_second_load_of_the_same_dictionary_reuses_the_parse() {
        let (_guard, root) = temp();
        let sources = file_sources(&[dictionary_in(&root, "en_US")]);

        assert!(!is_cached(&sources), "nothing has been parsed yet");

        let first = load_all(&sources).expect("loads");
        assert!(is_cached(&sources), "the parse must be remembered");

        let second = load_all(&sources).expect("loads again");

        assert!(first.check("hello"));
        assert!(second.check("hello"));
        assert!(!second.check("wrold"));
    }

    #[test]
    fn a_dictionary_that_changed_on_disk_is_parsed_again() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));

        let before = load_all(&sources).expect("loads");
        assert!(!before.check("wrold"));

        fs::write(&files.dic, "3\nhello\nworld\nwrold\n").expect("written");

        assert!(!is_cached(&sources), "the remembered parse is stale");

        let after = load_all(&sources).expect("loads again");

        assert!(after.check("wrold"), "the edited dictionary must be read again");
    }

    #[test]
    fn every_configured_language_is_loaded_in_order() {
        let (_guard, root) = temp();
        let english = dictionary_in(&root, "en_US");
        let german = dictionary_in(&root, "de_DE");
        fs::write(&german.dic, "1\nhaus\n").expect("written");

        let loaded = load_all(&file_sources(&[english, german])).expect("loads");

        assert!(loaded.check("hello"));
        assert!(loaded.check("haus"));
        assert_eq!(loaded.languages(), 2);
    }

    #[test]
    fn a_set_of_languages_is_cached_as_a_set_not_by_its_first_member() {
        let (_guard, root) = temp();
        let english = dictionary_in(&root, "en_US");
        let german = dictionary_in(&root, "de_DE");
        fs::write(&german.dic, "1\nhaus\n").expect("written");

        let one = load_all(&file_sources(from_ref(&english))).expect("loads");
        let both = load_all(&file_sources(&[english, german])).expect("loads");

        assert!(!one.check("haus"), "the monolingual dictionary must stay monolingual");
        assert!(both.check("haus"));
    }

    #[test]
    fn identical_pairs_reached_by_different_paths_are_loaded_once() {
        // Two directories holding byte-for-byte identical dictionaries are one dictionary, and
        // loading both would double the work and the memory for no gain.
        let (_first_guard, first) = temp();
        let (_second_guard, second) = temp();
        let _one = dictionary_in(&first, "en_US");
        let _two = dictionary_in(&second, "en_US");

        let sources = collect_sources("en_US", &[first, second], false, false);
        assert_eq!(sources.len(), 2, "distinct paths are two sources before contents are compared");

        let loaded = load_all(&sources).expect("loads");
        assert_eq!(loaded.languages(), 1, "identical contents collapse to one parsed dictionary");
    }

    #[test]
    fn a_dictionary_that_cannot_be_stamped_is_still_loaded_and_reported() {
        let (_guard, root) = temp();
        let sources = file_sources(&[DictionaryFiles {
            aff: root.join("gone.aff"),
            dic: root.join("gone.dic"),
        }]);

        let error = load_all(&sources).expect_err("nothing there");

        assert!(error.to_string().contains("gone.aff"), "{error}");
    }

    #[test]
    fn loading_no_sources_at_all_is_an_error_rather_than_an_empty_dictionary() {
        let error = load_all(&[]).expect_err("a dictionary of nothing answers nothing");

        assert!(matches!(error, Error::Setting { .. }));
    }

    // --- observed loading, for the findings cache --------------------------------------------

    #[test]
    fn observed_loading_reuses_the_parse_keyed_by_the_exact_consumed_bytes() {
        let (_guard, root) = temp();
        let sources = file_sources(&[dictionary_in(&root, "en_US")]);
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = Cell::new(0);
        let mut parse = |texts: &[super::LoadedPair]| {
            parse_count.set(parse_count.get() + 1);
            super::parse_all(texts)
        };
        let mut observed = Vec::new();

        let first = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| {
                observed.push((path.to_owned(), bytes.to_vec()));
            },
            &mut parse,
        )
        .expect("first load");
        let second = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect("cached load");

        assert_eq!(parse_count.get(), 1, "the second override must clone the parsed dictionary");
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].1, AFF.as_bytes());
        assert_eq!(observed[1].1, DIC.as_bytes());
        assert!(first.check("hello"));
        assert!(second.check("hello"));
    }

    #[test]
    fn observed_loading_rejects_an_empty_source_set() {
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let mut parse = super::parse_all;

        let error =
            load_all_observed_in(&cache, &[], &mut ignore_observation, &mut parse).expect_err("a dictionary of nothing answers nothing");

        assert!(matches!(error, Error::Setting { .. }));
    }

    #[test]
    fn observed_loading_reports_read_and_utf8_errors_by_exact_path() {
        let (_guard, root) = temp();
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let missing = DictionaryFiles {
            aff: root.join("missing.aff"),
            dic: root.join("missing.dic"),
        };
        let sources = file_sources(from_ref(&missing));
        let mut parse = super::parse_all;

        let error = load_all_observed_in(&cache, &sources, &mut ignore_observation, &mut parse).expect_err("the affix file is absent");
        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == &missing.aff && source.kind() == io::ErrorKind::NotFound),
            "{error:?}"
        );

        fs::write(&missing.aff, AFF).expect("affix");
        let error = load_all_observed_in(&cache, &sources, &mut ignore_observation, &mut parse).expect_err("the dictionary file is absent");
        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == &missing.dic && source.kind() == io::ErrorKind::NotFound),
            "{error:?}"
        );

        fs::write(&missing.aff, [0xff]).expect("invalid UTF-8 affix");
        fs::write(&missing.dic, DIC).expect("dictionary");
        let mut observed = Vec::new();
        let error = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| observed.push((path.to_owned(), bytes.to_vec())),
            &mut parse,
        )
        .expect_err("the affix file is not UTF-8");
        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == &missing.aff && source.kind() == io::ErrorKind::InvalidData),
            "{error:?}"
        );
        assert_eq!(
            observed,
            vec![(missing.aff.clone(), vec![0xff]), (missing.dic.clone(), DIC.as_bytes().to_vec()),]
        );

        fs::write(&missing.aff, AFF).expect("affix");
        fs::write(&missing.dic, [0xff]).expect("invalid UTF-8 dictionary");
        let error =
            load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect_err("the dictionary file is not UTF-8");
        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == &missing.dic && source.kind() == io::ErrorKind::InvalidData),
            "{error:?}"
        );
    }

    #[test]
    fn observed_loading_combines_every_language() {
        let (_guard, root) = temp();
        let english = dictionary_in(&root, "en_US");
        let german = dictionary_in(&root, "de_DE");
        fs::write(&german.dic, "1\nhaus\n").expect("written");
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let mut parse = super::parse_all;

        let loaded = load_all_observed_in(&cache, &file_sources(&[english, german]), &mut |_path, _bytes| {}, &mut parse).expect("loads");

        assert!(loaded.check("hello"));
        assert!(loaded.check("haus"));
        assert_eq!(loaded.languages(), 2);
    }

    #[test]
    fn the_embedded_dictionary_is_observed_as_its_own_bytes_not_a_file() {
        // F2: the bundled dictionary is parsed directly from the binary, so it is never written to
        // disk, but its exact bytes still reach the fingerprint under a stable synthetic path.
        let sources = collect_sources("en_US", &[], true, false);
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let mut parse = super::parse_all;
        let mut observed = Vec::new();

        let loaded = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| observed.push((path.to_owned(), bytes.len())),
            &mut parse,
        )
        .expect("loads");

        assert!(loaded.check("dictionary"));
        assert_eq!(observed.len(), 2, "the affix and dictionary bytes are both observed");
        assert!(observed[0].0.as_str().starts_with("<bundled:en_US.aff>"), "{:?}", observed[0].0);
        assert!(observed[1].0.as_str().starts_with("<bundled:en_US.dic>"), "{:?}", observed[1].0);
    }

    #[test]
    fn observed_loading_propagates_injected_and_hunspell_parser_errors() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let mut reject = |_texts: &[super::LoadedPair]| {
            Err(Error::Setting {
                key: String::from("injected"),
                detail: String::from("parser failure"),
            })
        };

        let error = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut reject).expect_err("injected parser failure");
        assert!(matches!(error, Error::Setting { .. }));

        fs::write(&files.dic, "not a word count\n").expect("malformed first dictionary");
        let mut parse = super::parse_all;
        let error = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect_err("first dictionary is malformed");
        assert!(matches!(error, Error::Engine(_)));

        let english = dictionary_in(&root, "en_US");
        let german = dictionary_in(&root, "de_DE");
        fs::write(&german.dic, "not a word count\n").expect("malformed later dictionary");
        let error = load_all_observed_in(&cache, &file_sources(&[english, german]), &mut |_path, _bytes| {}, &mut parse)
            .expect_err("later dictionary is malformed");
        assert!(matches!(error, Error::Engine(_)));
    }

    #[test]
    fn observed_fingerprints_preserve_exact_byte_boundaries() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let dictionary = load(&files).expect("control dictionary");
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = Cell::new(0);
        let mut parse = |_texts: &[super::LoadedPair]| {
            parse_count.set(parse_count.get() + 1);
            Ok(dictionary.clone())
        };
        let mut observed = Vec::new();

        fs::write(&files.aff, b"a").expect("first affix bytes");
        fs::write(&files.dic, b"bc").expect("first dictionary bytes");
        let _first = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| observed.push((path.to_owned(), bytes.to_vec())),
            &mut parse,
        )
        .expect("first byte layout");

        fs::write(&files.aff, b"ab").expect("second affix bytes");
        fs::write(&files.dic, b"c").expect("second dictionary bytes");
        let _second = load_all_observed_in(
            &cache,
            &sources,
            &mut |path, bytes| observed.push((path.to_owned(), bytes.to_vec())),
            &mut parse,
        )
        .expect("second byte layout");

        assert_eq!(
            parse_count.get(),
            2,
            "equal concatenations with different boundaries must not collide"
        );
        assert_eq!(
            observed,
            vec![
                (files.aff.clone(), b"a".to_vec()),
                (files.dic.clone(), b"bc".to_vec()),
                (files.aff, b"ab".to_vec()),
                (files.dic, b"c".to_vec()),
            ]
        );
    }

    #[test]
    fn concurrent_observed_cold_loads_converge_on_one_cache_entry() {
        let (_guard, root) = temp();
        let sources = file_sources(&[dictionary_in(&root, "en_US")]);
        let cache: Arc<Mutex<Cache>> = Arc::new(Mutex::new(Vec::new()));
        let parsed = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let mut threads = Vec::new();

        for _ in 0..2 {
            let sources = sources.clone();
            let cache = Arc::clone(&cache);
            let parsed = Arc::clone(&parsed);
            let barrier = Arc::clone(&barrier);
            threads.push(thread::spawn(move || {
                let mut parse = |texts: &[super::LoadedPair]| {
                    let _previous = parsed.fetch_add(1, Ordering::Relaxed);
                    let _wait = barrier.wait();
                    super::parse_all(texts)
                };
                load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect("concurrent load")
            }));
        }

        for thread in threads {
            assert!(thread.join().expect("thread").check("hello"));
        }
        assert_eq!(parsed.load(Ordering::Relaxed), 2, "both cold callers must have missed together");
        assert_eq!(cache.lock().expect("cache").len(), 1, "duplicate keys must converge");
    }

    #[test]
    fn observed_loading_invalidates_when_consumed_bytes_change_even_if_metadata_does_not_help() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = Cell::new(0);
        let mut parse = |texts: &[super::LoadedPair]| {
            parse_count.set(parse_count.get() + 1);
            super::parse_all(texts)
        };

        let before = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect("first load");
        fs::write(&files.dic, "2\nhello\nwrold\n").expect("same-length dictionary edit");
        let after = load_all_observed_in(&cache, &sources, &mut |_path, _bytes| {}, &mut parse).expect("changed load");

        assert_eq!(parse_count.get(), 2);
        assert!(!before.check("wrold"));
        assert!(after.check("wrold"));
    }

    // --- the parsed-dictionary cache ---------------------------------------------------------

    #[test]
    fn the_cache_does_not_grow_without_bound() {
        let (_guard, root) = temp();
        let parsed: Mutex<Cache> = Mutex::new(Vec::new());
        let dictionary = load(&dictionary_in(&root, "en_US")).expect("loads");
        let mut sets = Vec::new();

        for index in 0..=CACHE_LIMIT {
            let sources = file_sources(&[dictionary_in(&root, &format!("xx_{index}"))]);
            let keys = CacheKey::Stamps(stamps(&sources).expect("the files are there"));
            remember_in(&parsed, keys.clone(), &dictionary);
            sets.push(keys);
        }

        let held = parsed.lock().expect("the cache is not poisoned").len();

        assert_eq!(held, CACHE_LIMIT, "the cache must be bounded");
        assert!(
            remembered_in(&parsed, &sets[0]).is_none(),
            "the oldest set must have been forgotten"
        );
    }

    #[test]
    fn a_cache_a_panicking_thread_left_locked_remembers_nothing_rather_than_failing_the_run() {
        let (_guard, root) = temp();
        let sources = file_sources(&[dictionary_in(&root, "en_US")]);
        let keys = CacheKey::Stamps(stamps(&sources).expect("the files are there"));
        let dictionary = load(&dictionary_in(&root, "en_US")).expect("loads");
        let parsed: Arc<Mutex<Cache>> = Arc::new(Mutex::new(Vec::new()));

        let locked = Arc::clone(&parsed);
        let outcome = thread::spawn(move || {
            let _guard = locked.lock().expect("the cache starts out usable");

            panic!("failing on purpose while the cache is locked");
        })
        .join();
        assert!(outcome.is_err(), "the thread was meant to fail");

        remember_in(&parsed, keys.clone(), &dictionary);

        assert!(
            remembered_in(&parsed, &keys).is_none(),
            "a locked cache must not have been written to"
        );
    }

    // --- automatic search directories --------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn non_utf8_standard_directories_are_skipped_and_an_unstamped_parse_is_not_cached() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let invalid = PathBuf::from(OsString::from_vec(vec![0xff]));
        let paths = automatic_paths_from(Some(invalid.clone()), Some(invalid));

        assert_eq!(paths.len(), 5, "only the fixed UTF-8 search paths remain");

        let (_guard, root) = temp();
        let dictionary = load(&dictionary_in(&root, "en_US")).expect("dictionary");
        remember_stamped(None, &dictionary);
    }

    #[test]
    fn the_standard_locations_are_searched_when_system_discovery_is_on() {
        let paths = super::automatic_paths();

        assert!(
            paths.iter().any(|path| path.as_str().contains("hunspell")),
            "expected a Hunspell directory among {paths:?}"
        );
    }

    // --- the embedded dictionary -------------------------------------------------------------

    #[test]
    fn the_binary_carries_a_dictionary_for_american_english_and_nothing_else() {
        assert!(is_bundled("en_US"));
        assert!(!is_bundled("de_DE"));
    }

    #[test]
    fn the_bundled_dictionary_parses_as_a_dictionary() {
        let &(_language, aff, dic) = super::BUNDLED.first().expect("one bundled dictionary");
        let dictionary = Dictionary::new(aff, dic).expect("the bundled dictionary must parse");

        assert!(dictionary.check("dictionary"));
        assert!(!dictionary.check("wrold"));
    }

    // --- T2: isolated stamped dictionary cache ---

    #[test]
    fn stamped_cache_reuse_across_distinct_sources_uses_local_cache() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = AtomicUsize::new(0);

        let first = super::load_all_in(&cache, &sources, &parse_count).expect("first load");
        assert!(first.check("hello"), "first load must work");
        assert_eq!(parse_count.load(Ordering::Relaxed), 1, "first load must parse");

        let second = super::load_all_in(&cache, &sources, &parse_count).expect("second load");
        assert!(second.check("hello"), "reused parse must work");
        assert_eq!(parse_count.load(Ordering::Relaxed), 1, "second load must reuse the cached parse");
    }

    #[test]
    fn stamped_cache_invalidates_when_file_changes() {
        let (_guard, root) = temp();
        let files = dictionary_in(&root, "en_US");
        let sources = file_sources(from_ref(&files));
        let cache: Mutex<Cache> = Mutex::new(Vec::new());
        let parse_count = AtomicUsize::new(0);

        let _first = super::load_all_in(&cache, &sources, &parse_count).expect("first load");
        assert_eq!(parse_count.load(Ordering::Relaxed), 1);

        // Touch the file to change its stamp.
        fs::write(&files.dic, "2\nalpha\nbeta\n").expect("rewritten");

        let second = super::load_all_in(&cache, &sources, &parse_count).expect("second load");
        assert_eq!(parse_count.load(Ordering::Relaxed), 2, "changed file must trigger a re-parse");
        assert!(second.check("alpha"));
    }

    #[test]
    fn local_cache_does_not_interfere_with_other_tests() {
        // Multiple local caches can exist at the same time without cross-contamination.
        let (_guard, root) = temp();
        let files_a = dictionary_in(&root, "en_US");
        let (_guard2, root2) = temp();
        let files_b = dictionary_in(&root2, "de_DE");
        fs::write(&files_b.dic, "1\nhaus\n").expect("written");

        let cache_a: Mutex<Cache> = Mutex::new(Vec::new());
        let cache_b: Mutex<Cache> = Mutex::new(Vec::new());
        let count_a = AtomicUsize::new(0);
        let count_b = AtomicUsize::new(0);

        let a = super::load_all_in(&cache_a, &file_sources(from_ref(&files_a)), &count_a).expect("loads a");
        let b = super::load_all_in(&cache_b, &file_sources(from_ref(&files_b)), &count_b).expect("loads b");

        assert!(a.check("hello"));
        assert!(b.check("haus"));
        assert_eq!(count_a.load(Ordering::Relaxed), 1);
        assert_eq!(count_b.load(Ordering::Relaxed), 1);

        // Reuse in each own cache independently.
        let _a2 = super::load_all_in(&cache_a, &file_sources(from_ref(&files_a)), &count_a).expect("reloads a");
        assert_eq!(count_a.load(Ordering::Relaxed), 1, "cache_a reuses");
        assert_eq!(count_b.load(Ordering::Relaxed), 1, "cache_b untouched");
    }
}
#[cfg(all(test, not(coverage_nightly)))]
mod measurement {
    use super::{BUNDLED, OBSERVED_PARSE_COUNT};
    use crate::config::Config;
    use crate::engine;
    use camino::Utf8PathBuf;
    use core::sync::atomic::Ordering;
    use std::fs;
    use std::time::Instant;
    use tempfile::TempDir;

    #[test]
    #[ignore = "targeted dictionary cache measurement"]
    fn measure_observed_multi_override_dictionary_reuse() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let &(language, aff, dic) = BUNDLED.first().expect("bundled dictionary");
        fs::write(root.join(format!("{language}.aff")), aff).expect("affix");
        fs::write(root.join(format!("{language}.dic")), dic).expect("dictionary");
        let base = Config {
            languages: vec![language.to_owned()],
            search_paths: vec![root.clone()],
            ..Config::default()
        };
        OBSERVED_PARSE_COUNT.store(0, Ordering::Relaxed);

        let cold_started = Instant::now();
        let _cold = engine::build_observed(&base, &root, &mut |_path, _bytes| {}).expect("cold build");
        let cold = cold_started.elapsed();
        let warm_started = Instant::now();
        for override_key in 0..16 {
            let mut config = base.clone();
            config.words.push(format!("overrideword{override_key}"));
            let _warm = engine::build_observed(&config, &root, &mut |_path, _bytes| {}).expect("override build");
        }
        let warm = warm_started.elapsed();
        let parses = OBSERVED_PARSE_COUNT.load(Ordering::Relaxed);

        eprintln!(
            "observed dictionary builds: parses={parses}, cold={cold:?}, 16 cached overrides={warm:?}, cached mean={:?}",
            warm / 16
        );
        assert_eq!(parses, 1, "all override keys must reuse the first parsed dictionary");
        drop(guard);
    }
}
