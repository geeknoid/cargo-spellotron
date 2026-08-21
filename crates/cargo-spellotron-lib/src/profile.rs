//! Resolves each file to its effective checking configuration.
//!
//! Resolution is cached behind a read-mostly lock so the common path only needs a shared read lock.

#![cfg_attr(coverage_nightly, coverage(off))]

use crate::config::{Config, Layers, OverrideKey, ResolutionPlan};
use crate::discover;
use crate::findings_cache;
use crate::patterns;
use crate::project_root::ProjectRoot;
use crate::{Error, engine};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::Language;
use cargo_spellotron_engine::WordChecker;
use core::panic::AssertUnwindSafe;
use core::sync::atomic::{AtomicUsize, Ordering};
use rustc_hash::{FxHashMap, FxHashSet};
use std::panic::catch_unwind;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, mpsc};
use std::thread;

/// The settings and the checker that apply to one file.
///
/// Resolves per-file overrides and returns shared settings/checkers for concurrent use.
/// Uses owned values so the cache can grow while threads hold results.
pub trait Profile: Sync {
    /// The settings and checker to use for `path`.
    ///
    /// # Errors
    ///
    /// Fails if the settings for this path cannot be resolved, or if the checker they describe
    /// cannot be built — a dictionary that is not there, or a word list that is not readable.
    fn for_path(&self, path: &Utf8Path) -> Result<Resolved, Error>;

    /// The workspace whose application checks may use the persistent findings cache.
    fn cache_root(&self) -> Option<&Utf8Path>;
}

/// What applies to one file.
#[derive(Debug, Clone)]
pub struct Resolved {
    /// The settings in force.
    pub config: Arc<Config>,

    /// The checker they describe.
    pub checker: WordChecker,

    ignores: CompiledIgnores,
    syntax: Arc<discover::Overrides>,
    cache_fingerprint: [u8; 32],
    root: Option<ProjectRoot>,
}

#[derive(Debug, Clone)]
enum CompiledIgnores {
    Ready(Arc<patterns::Ignores>),
    Invalid(Arc<str>),
}

impl Resolved {
    fn new(config: Arc<Config>, checker: WordChecker, input_fingerprint: [u8; 32], root: Option<ProjectRoot>) -> Self {
        let ignores = match patterns::Ignores::compile(&config.skip_patterns) {
            Ok(ignores) => CompiledIgnores::Ready(Arc::new(ignores)),
            Err(error) => CompiledIgnores::Invalid(Arc::from(error.to_string())),
        };
        let syntax = Arc::new(discover::Overrides::new(&config.syntax));
        let cache_fingerprint = findings_cache::resolved_fingerprint(&config, input_fingerprint);

        Self {
            config,
            checker,
            ignores,
            syntax,
            cache_fingerprint,
            root,
        }
    }

    /// The skip patterns compiled with these settings.
    pub(crate) fn ignores(&self) -> Result<&patterns::Ignores, Error> {
        match &self.ignores {
            CompiledIgnores::Ready(ignores) => Ok(ignores),
            CompiledIgnores::Invalid(message) => Err(Error::Setting {
                key: String::from("options.skip-patterns"),
                detail: message.to_string(),
            }),
        }
    }

    /// The source language selected by these settings, without consulting a global cache.
    #[must_use]
    pub(crate) fn language_for(&self, path: &Utf8Path) -> Option<Language> {
        self.syntax.of(path).or_else(|| Language::from_path(path.as_std_path()))
    }

    #[must_use]
    pub(crate) const fn cache_fingerprint(&self) -> [u8; 32] {
        self.cache_fingerprint
    }

    pub(crate) const fn project_root(&self) -> Option<&ProjectRoot> {
        self.root.as_ref()
    }
}

/// One configuration for every file, for callers that have already resolved it.
#[derive(Debug)]
pub struct Fixed {
    resolved: Resolved,
}

impl Fixed {
    /// Creates a profile that answers with the same settings whatever it is asked about.
    #[must_use]
    pub fn new(config: Config, checker: WordChecker) -> Self {
        let config = Arc::new(config);

        Self {
            resolved: Resolved::new(config, checker, [0; 32], None),
        }
    }
}

impl Profile for Fixed {
    fn for_path(&self, _path: &Utf8Path) -> Result<Resolved, Error> {
        Ok(self.resolved.clone())
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn cache_root(&self) -> Option<&Utf8Path> {
        None
    }
}

/// Settings resolved per file from a stack of configuration layers.
///
/// Checkers are cached by override key, not by path, so distinct configurations are built once.
#[derive(Debug)]
pub(crate) struct Layered {
    plan: ResolutionPlan,
    root: Utf8PathBuf,
    confined_root: ProjectRoot,

    /// Configurations interned by override key.
    settings: Mutex<FxHashMap<OverrideKey, Arc<Config>>>,

    /// Checkers interned by override key. Read-mostly: the common path only needs a shared lock.
    built: RwLock<FxHashMap<OverrideKey, BuiltEntry>>,
}

#[derive(Debug)]
enum BuiltEntry {
    Ready(Resolved),
    InFlight(Arc<BuildFlight>),
}

#[derive(Debug)]
struct BuildFlight {
    state: Mutex<BuildState>,
    changed: Condvar,

    #[cfg(any(test, coverage_nightly))]
    waiters: AtomicUsize,
}

#[derive(Debug)]
enum BuildState {
    Running,
    Ready(Resolved),
    Retry,
}

enum BuildAction {
    Ready(Resolved),
    Wait(Arc<BuildFlight>),
    Build(Arc<BuildFlight>),
}

struct PendingBuild<'a> {
    profile: &'a Layered,
    key: &'a OverrideKey,
    flight: Arc<BuildFlight>,
    published: bool,
}

pub(crate) struct ResolutionFailure {
    pub(crate) config: Option<Arc<Config>>,
    pub(crate) error: Error,
}

impl Layered {
    /// Creates a profile that resolves `layers` against each path it is asked about.
    pub(crate) fn new(layers: &Layers, root: Utf8PathBuf) -> Result<Self, Error> {
        let confined_root = ProjectRoot::new(&root)?;
        Ok(Self {
            plan: ResolutionPlan::new(layers, confined_root.clone())?,
            root,
            confined_root,
            settings: Mutex::new(FxHashMap::default()),
            built: RwLock::new(FxHashMap::default()),
        })
    }

    /// The settings that apply generally, with no file in mind.
    ///
    /// This is what file discovery is driven by, since which files to look at cannot itself depend
    /// on which file is being looked at.
    ///
    /// # Errors
    ///
    /// Fails if the layers disagree in a way that cannot be resolved.
    pub(crate) fn base(&self) -> Result<Config, Error> {
        Ok((*self.config_for_key(Vec::new())?).clone())
    }

    /// Builds the checker for the general settings, before any file is read.
    ///
    /// A missing dictionary is a reason the tool cannot run, not a fault in a particular file, and
    /// a user who has not installed one should be told so immediately rather than once per file.
    /// Priming also means the common case — a project with no overrides, or none that match — has
    /// its checker built once, up front.
    ///
    /// # Errors
    ///
    /// Fails if the dictionary cannot be found or loaded, or a configured word list cannot be read.
    pub(crate) fn prime(&self) -> Result<(), Error> {
        let _ignored = self.for_path(&self.root.clone())?;

        Ok(())
    }

    pub(crate) fn prime_paths(&self, paths: &[Utf8PathBuf]) -> Result<(), Error> {
        let mut seen = FxHashSet::default();
        let mut keys = Vec::new();
        for path in paths {
            let key = self.key_for(path)?;
            if seen.insert(key.clone()) {
                keys.push(key);
            }
        }

        self.prime_keys_with(&keys, |key| self.resolve_key(key))
    }

    #[expect(clippy::unused_self, reason = "keeps the injectable priming worker tied to its profile")]
    fn prime_keys_with(
        &self,
        keys: &[OverrideKey],
        resolve: impl Fn(&OverrideKey) -> Result<Resolved, Error> + Send + Sync,
    ) -> Result<(), Error> {
        if keys.len() < 2 {
            let mut keys = keys.to_vec();
            if let Some(key) = keys.pop() {
                let _resolved = resolve(&key)?;
            }
            return Ok(());
        }

        let workers = thread_count().min(keys.len());
        let next = AtomicUsize::new(0);
        let (results, received) = mpsc::channel();

        thread::scope(|scope| {
            for _worker in 0..workers {
                let results = results.clone();
                let keys = &keys;
                let next = &next;
                let resolve = &resolve;
                let _worker = scope.spawn(move || {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(key) = keys.get(index) else {
                            break;
                        };
                        // PANIC CONTINUATION: catch per-override-key build panics so one
                        // broken configuration path does not crash the LSP server; see
                        // DESIGN.md §Panic continuation.
                        let result = catch_unwind(AssertUnwindSafe(|| resolve(key))).unwrap_or_else(|_panic| {
                            Err(Error::Setting {
                                key: String::from("overrides"),
                                detail: String::from("a checker build panicked while reloading editor documents"),
                            })
                        });
                        let _ignored = results.send((index, result));
                    }
                });
            }
            drop(results);
        });

        let mut first_error = None;
        for (index, result) in received {
            if let Err(error) = result
                && first_error.as_ref().is_none_or(|(first, _error)| index < *first)
            {
                first_error = Some((index, error));
            }
        }

        first_error.map_or(Ok(()), |(_index, error)| Err(error))
    }

    /// The settings that apply to `path`, without building a checker for them.
    ///
    /// # Errors
    ///
    /// Fails if the layers disagree in a way that cannot be resolved.
    #[cfg(test)]
    pub(crate) fn settings_for(&self, path: &Utf8Path) -> Result<Arc<Config>, Error> {
        let key = self.key_for(path)?;
        self.config_for_key(key)
    }

    fn key_for(&self, path: &Utf8Path) -> Result<OverrideKey, Error> {
        self.plan.matching(&relative_to(&self.root, path))
    }

    fn config_for_key(&self, key: OverrideKey) -> Result<Arc<Config>, Error> {
        let mut settings = self.settings.lock().map_err(|_poisoned| Error::Setting {
            key: String::from("overrides"),
            detail: String::from("a thread failed while resolving the settings for a file"),
        })?;

        if let Some(config) = settings.get(&key) {
            return Ok(Arc::clone(config));
        }

        let config = Arc::new(self.plan.resolve(&key)?);
        let _previous = settings.insert(key, Arc::clone(&config));
        drop(settings);

        Ok(config)
    }

    pub(crate) fn resolve_for_path(&self, path: &Utf8Path, unusable: &[Config]) -> Result<Option<Resolved>, ResolutionFailure> {
        let key = self.key_for(path).map_err(|error| ResolutionFailure { config: None, error })?;
        let build_key = key.clone();
        let mut failed_config = None;

        self.resolve_key_with(&key, || {
            let config = self.config_for_key(build_key)?;
            failed_config = Some(Arc::clone(&config));
            if unusable.iter().any(|failed| failed == config.as_ref()) {
                Ok(None)
            } else {
                self.build(config).map(Some)
            }
        })
        .map_err(|error| ResolutionFailure {
            config: failed_config,
            error,
        })
    }

    fn build(&self, config: Arc<Config>) -> Result<Resolved, Error> {
        let mut fingerprint = findings_cache::CheckerFingerprint::new(&config)?;
        let checker = engine::build_observed(&config, &self.root, &mut |path, bytes| fingerprint.observe(path, bytes))?;
        let input_fingerprint = fingerprint.finish();

        Ok(Resolved::new(config, checker, input_fingerprint, Some(self.confined_root.clone())))
    }

    fn resolve_key(&self, key: &OverrideKey) -> Result<Resolved, Error> {
        let build_key = key.clone();
        self.resolve_key_with(key, || {
            let config = self.config_for_key(build_key)?;
            self.build(config).map(Some)
        })?
        .ok_or_else(skipped_resolution_error)
    }

    fn resolve_key_with(
        &self,
        key: &OverrideKey,
        build: impl FnOnce() -> Result<Option<Resolved>, Error>,
    ) -> Result<Option<Resolved>, Error> {
        let mut build = Some(build);

        loop {
            match self.build_action(key) {
                BuildAction::Ready(resolved) => return Ok(Some(resolved)),
                BuildAction::Wait(flight) => {
                    if let Some(resolved) = flight.wait() {
                        return Ok(Some(resolved));
                    }
                }
                BuildAction::Build(flight) => {
                    let mut pending = PendingBuild::new(self, key, Arc::clone(&flight));
                    let Some(resolved) = build.take().expect("a caller can build a key only once")()? else {
                        return Ok(None);
                    };

                    self.publish(key, &flight, resolved.clone());
                    pending.published = true;

                    return Ok(Some(resolved));
                }
            }
        }
    }

    fn build_action(&self, key: &OverrideKey) -> BuildAction {
        // Fast path: a shared read lock is enough when the key is already built.
        {
            let built = self.built.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = built.get(key) {
                return match entry {
                    BuiltEntry::Ready(resolved) => BuildAction::Ready(resolved.clone()),
                    BuiltEntry::InFlight(flight) => BuildAction::Wait(Arc::clone(flight)),
                };
            }
        }

        // Slow path: take the write lock and recheck before inserting.
        let mut built = self.built.write().unwrap_or_else(PoisonError::into_inner);

        if let Some(entry) = built.get(key) {
            return match entry {
                BuiltEntry::Ready(resolved) => BuildAction::Ready(resolved.clone()),
                BuiltEntry::InFlight(flight) => BuildAction::Wait(Arc::clone(flight)),
            };
        }

        let flight = Arc::new(BuildFlight::new());
        let _previous = built.insert(key.clone(), BuiltEntry::InFlight(Arc::clone(&flight)));
        drop(built);

        BuildAction::Build(flight)
    }

    fn publish(&self, key: &OverrideKey, flight: &Arc<BuildFlight>, resolved: Resolved) {
        let mut built = self.built.write().unwrap_or_else(PoisonError::into_inner);

        if let Some(entry) = built.get_mut(key)
            && matches!(entry, BuiltEntry::InFlight(current) if Arc::ptr_eq(current, flight))
        {
            *entry = BuiltEntry::Ready(resolved.clone());
        }

        drop(built);
        flight.complete(resolved);
    }

    fn abandon(&self, key: &OverrideKey, flight: &Arc<BuildFlight>) {
        let mut built = self.built.write().unwrap_or_else(PoisonError::into_inner);
        let remove = matches!(built.get(key), Some(BuiltEntry::InFlight(current)) if Arc::ptr_eq(current, flight));

        if remove {
            let _removed = built.remove(key);
        }

        drop(built);
        flight.retry();
    }

    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn wait_for_waiters(&self, key: &OverrideKey, expected: usize) {
        use core::time::Duration;
        use std::time::Instant;

        let flight = {
            let built = self.built.read().unwrap_or_else(PoisonError::into_inner);
            let Some(BuiltEntry::InFlight(flight)) = built.get(key) else {
                panic!("override key has no in-flight build");
            };
            let flight = Arc::clone(flight);
            drop(built);
            flight
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = lock_recover(&flight.state);

        while flight.waiters.load(Ordering::Acquire) < expected {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!(
                    "only {} of {expected} callers waited for the override key",
                    flight.waiters.load(Ordering::Acquire)
                );
            };
            let (next, timeout) = flight
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            assert!(
                !timeout.timed_out() || flight.waiters.load(Ordering::Acquire) >= expected,
                "only {} of {expected} callers waited for the override key",
                flight.waiters.load(Ordering::Acquire)
            );
        }
        drop(state);
    }
}

impl Profile for Layered {
    fn for_path(&self, path: &Utf8Path) -> Result<Resolved, Error> {
        self.resolve_for_path(path, &[])
            .map_err(|failure| failure.error)?
            .ok_or_else(skipped_resolution_error)
    }

    fn cache_root(&self) -> Option<&Utf8Path> {
        Some(&self.root)
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl BuildFlight {
    const fn new() -> Self {
        Self {
            state: Mutex::new(BuildState::Running),
            changed: Condvar::new(),

            #[cfg(any(test, coverage_nightly))]
            waiters: AtomicUsize::new(0),
        }
    }

    fn wait(&self) -> Option<Resolved> {
        let mut state = lock_recover(&self.state);

        loop {
            match &*state {
                BuildState::Ready(resolved) => {
                    let resolved = resolved.clone();
                    drop(state);
                    return Some(resolved);
                }
                BuildState::Retry => {
                    drop(state);
                    return None;
                }
                BuildState::Running => state = self.wait_running(state),
            }
        }
    }

    fn wait_running<'a>(&self, state: MutexGuard<'a, BuildState>) -> MutexGuard<'a, BuildState> {
        self.waiter_started();
        let state = wait_recover(&self.changed, state);
        self.waiter_finished();
        state
    }

    #[cfg(any(test, coverage_nightly))]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn waiter_started(&self) {
        let _previous = self.waiters.fetch_add(1, Ordering::Release);
        self.changed.notify_all();
    }

    #[cfg(not(any(test, coverage_nightly)))]
    #[cfg_attr(coverage_nightly, coverage(off))]
    #[expect(clippy::unused_self, reason = "matches the test instrumentation method")]
    const fn waiter_started(&self) {}

    #[cfg(any(test, coverage_nightly))]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn waiter_finished(&self) {
        let _previous = self.waiters.fetch_sub(1, Ordering::Release);
    }

    #[cfg(not(any(test, coverage_nightly)))]
    #[cfg_attr(coverage_nightly, coverage(off))]
    #[expect(clippy::unused_self, reason = "matches the test instrumentation method")]
    const fn waiter_finished(&self) {}

    fn complete(&self, resolved: Resolved) {
        let mut state = lock_recover(&self.state);
        *state = BuildState::Ready(resolved);
        drop(state);
        self.changed.notify_all();
    }

    fn retry(&self) {
        let mut state = lock_recover(&self.state);
        *state = BuildState::Retry;
        drop(state);
        self.changed.notify_all();
    }
}

impl<'a> PendingBuild<'a> {
    const fn new(profile: &'a Layered, key: &'a OverrideKey, flight: Arc<BuildFlight>) -> Self {
        Self {
            profile,
            key,
            flight,
            published: false,
        }
    }
}

impl Drop for PendingBuild<'_> {
    fn drop(&mut self) {
        if !self.published {
            self.profile.abandon(self.key, &self.flight);
        }
    }
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn wait_recover<'a, T>(condition: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condition.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn skipped_resolution_error() -> Error {
    Error::Setting {
        key: String::from("overrides"),
        detail: String::from("profile resolution was skipped without an unusable configuration"),
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn thread_count() -> usize {
    thread::available_parallelism().map_or(1, core::num::NonZero::get).min(16)
}

/// Expresses `path` relative to `root`, so that a glob written in a configuration file can match.
///
/// An override says `paths = ["docs/**"]`, which is a statement about the project rather than about
/// the machine it is checked out on. Matching it against an absolute path would mean it never
/// matched, and the block would sit in the file doing nothing.
#[must_use]
pub(crate) fn relative_to(root: &Utf8Path, path: &Utf8Path) -> Utf8PathBuf {
    path.strip_prefix(root).unwrap_or(path).to_owned()
}

#[cfg(test)]
mod tests {
    use super::{Fixed, Layered, Profile, relative_to};

    use crate::Error;
    use crate::config::Config;
    use crate::config::{Layers, RawConfig, Source};
    use crate::{engine, findings_cache};
    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Dictionary, Policy, WordChecker};
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::fs;
    use std::sync::{Arc, Barrier, mpsc};
    use std::thread;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "2\nthe\nword\n";

    fn checker() -> WordChecker {
        WordChecker::new(Dictionary::new(AFF, DIC).expect("the fixture dictionary loads"), Policy::new())
    }

    fn resolved() -> super::Resolved {
        Fixed::new(Config::default(), checker())
            .for_path(Utf8Path::new("source.rs"))
            .expect("resolved")
    }

    fn layers(text: &str) -> Layers {
        let raw: RawConfig = toml::from_str(text).expect("the fixture configuration parses");
        let mut layers = Layers::new();

        layers.push(Source::Project(Utf8PathBuf::from("/project/spellotron.toml")), raw);

        layers
    }

    #[test]
    fn a_fixed_profile_answers_the_same_for_every_path() {
        let profile = Fixed::new(Config::default(), checker());

        let first = profile.for_path(Utf8Path::new("a.rs")).expect("settings").config.min_length;
        let second = profile.for_path(Utf8Path::new("b.rs")).expect("settings").config.min_length;

        assert_eq!(first, second);
        assert_eq!(profile.cache_root(), None);
    }

    #[test]
    fn an_invalid_skip_pattern_is_held_and_reported_when_the_ignores_are_asked_for() {
        // The pattern is compiled once, when the checker is built, rather than once per file: a
        // typo in `options.skip-patterns` should be a settings problem, not a per-file crash.
        let config = Config {
            skip_patterns: vec![String::from("(")],
            ..Config::default()
        };
        let profile = Fixed::new(config, checker());

        let resolved = profile.for_path(Utf8Path::new("a.rs")).expect("settings still resolve");
        let error = resolved.ignores().expect_err("the invalid pattern is reported lazily");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "options.skip-patterns"),
            "{error}"
        );
        assert!(error.to_string().contains("valid regular expression"), "{error}");
    }

    #[test]
    fn a_path_is_made_relative_to_the_root_before_it_is_matched() {
        assert_eq!(
            relative_to(Utf8Path::new("/project"), Utf8Path::new("/project/docs/guide.md")),
            Utf8PathBuf::from("docs/guide.md")
        );
    }

    #[test]
    fn a_path_outside_the_root_is_left_as_it_is() {
        assert_eq!(
            relative_to(Utf8Path::new("/project"), Utf8Path::new("/elsewhere/guide.md")),
            Utf8PathBuf::from("/elsewhere/guide.md")
        );
    }

    #[test]
    fn an_override_applies_to_the_files_it_names_and_no_others() {
        let text = "[options]\nmin-length = 3\n\n[[overrides]]\npaths = [\"docs/**\"]\noptions.min-length = 9\n";
        let profile = Layered::new(&layers(text), Utf8PathBuf::from("/project")).expect("profile");

        assert_eq!(profile.base().expect("base settings").min_length, 3);

        // The dictionary cannot be built in a test environment, so the settings are what is
        // asserted on; that they are reached at all is the point.
        let resolved = profile.settings_for(Utf8Path::new("/project/docs/guide.md")).expect("settings");

        assert_eq!(resolved.min_length, 9);
        assert_eq!(
            profile
                .settings_for(Utf8Path::new("/project/src/main.rs"))
                .expect("settings")
                .min_length,
            3
        );
    }

    #[test]
    fn fast_resolution_matches_the_provenance_path_and_interns_each_override_set() {
        let text = "[options]\nmin-length = 3\n\n[[overrides]]\npaths = [\"docs/**\"]\noptions.min-length = 9\n";
        let layers = layers(text);
        let explained = layers.resolve(Some(Utf8Path::new("docs/guide.md"))).expect("explained");
        let profile = Layered::new(&layers, Utf8PathBuf::from("/project")).expect("profile");

        let first = profile.settings_for(Utf8Path::new("/project/docs/guide.md")).expect("settings");
        let second = profile.settings_for(Utf8Path::new("/project/docs/other.md")).expect("settings");
        let base = profile.settings_for(Utf8Path::new("/project/src/lib.rs")).expect("settings");

        assert_eq!(*first, explained.config);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &base));
    }

    #[test]
    fn checkers_are_interned_by_matched_override_set() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("xx_XX.aff"), AFF).expect("affix");
        fs::write(root.join("xx_XX.dic"), DIC).expect("dictionary");
        let text = format!(
            "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\"{}\"]\n\
             [[overrides]]\npaths = [\"docs/**\"]\noptions.min-length = 9\n",
            root.as_str().replace('\\', "\\\\")
        );
        let profile = Layered::new(&layers(&text), root.clone()).expect("profile");

        let first = profile.for_path(&root.join("docs/a.md")).expect("resolved");
        let second = profile.for_path(&root.join("docs/b.md")).expect("resolved");

        assert!(Arc::ptr_eq(&first.config, &second.config));
        assert!(core::ptr::eq(first.checker.policy(), second.checker.policy()));
    }

    #[test]
    fn checker_fingerprint_uses_the_exact_bytes_observed_during_construction() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("xx_XX.aff"), AFF).expect("affix");
        fs::write(root.join("xx_XX.dic"), DIC).expect("dictionary");
        let words = root.join("words.txt");
        fs::write(&words, "snapshotword\n").expect("word list");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            word_files: vec![words.clone()],
            ..Config::default()
        };
        let mut fingerprint = findings_cache::CheckerFingerprint::new(&config).expect("fingerprint");

        let built = engine::build_observed(&config, &root, &mut |path, bytes| {
            fingerprint.observe(path, bytes);
            if path == words {
                fs::write(&words, "replacementword\n").expect("deterministic mutation after the observed read");
            }
        })
        .expect("checker");
        let observed = fingerprint.finish();

        assert!(built.accepts("snapshotword"));
        assert!(!built.accepts("replacementword"));
        assert_ne!(
            observed,
            findings_cache::checker_fingerprint(&config, &root).expect("current fingerprint")
        );
        fs::write(&words, "snapshotword\n").expect("restore observed input");
        assert_eq!(
            observed,
            findings_cache::checker_fingerprint(&config, &root).expect("observed fingerprint")
        );
    }

    #[test]
    fn identical_override_keys_have_one_builder() {
        let profile = Layered::new(&layers(""), Utf8PathBuf::from("/project")).expect("profile");
        let builds = AtomicUsize::new(0);
        let (started, builder_started) = mpsc::channel();
        let release = Barrier::new(2);

        thread::scope(|scope| {
            let builder = scope.spawn(|| {
                profile.resolve_key_with(&Vec::new(), || {
                    let _previous = builds.fetch_add(1, Ordering::Relaxed);
                    started.send(()).expect("builder started");
                    let _released = release.wait();
                    Ok(Some(resolved()))
                })
            });
            builder_started.recv().expect("builder starts");
            let waiters: Vec<_> = (0..7)
                .map(|_| scope.spawn(|| profile.resolve_key_with(&Vec::new(), || unexpected_build(&builds))))
                .collect();
            profile.wait_for_waiters(&Vec::new(), waiters.len());
            let _released = release.wait();

            let _resolved = builder
                .join()
                .expect("builder does not panic")
                .expect("builder succeeds")
                .expect("builder is not skipped");
            for waiter in waiters {
                let _resolved = waiter
                    .join()
                    .expect("waiter does not panic")
                    .expect("waiter succeeds")
                    .expect("waiter is not skipped");
            }
        });

        assert_eq!(builds.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn build_flights_wake_waiters_with_ready_and_retry_outcomes() {
        fn wait_until_blocked(flight: &super::BuildFlight) {
            while flight.waiters.load(Ordering::Acquire) == 0 {
                thread::yield_now();
            }
        }

        thread::scope(|scope| {
            let ready = Arc::new(super::BuildFlight::new());
            let waiter_flight = Arc::clone(&ready);
            let waiter = scope.spawn(move || waiter_flight.wait());
            wait_until_blocked(&ready);
            ready.complete(resolved());
            assert!(waiter.join().expect("ready waiter does not panic").is_some());

            let retry = Arc::new(super::BuildFlight::new());
            let waiter_flight = Arc::clone(&retry);
            let waiter = scope.spawn(move || waiter_flight.wait());
            wait_until_blocked(&retry);
            retry.retry();
            assert!(waiter.join().expect("retry waiter does not panic").is_none());
        });
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    #[expect(clippy::unnecessary_wraps, reason = "matches the builder closure signature")]
    fn unexpected_build(builds: &AtomicUsize) -> Result<Option<super::Resolved>, Error> {
        let _previous = builds.fetch_add(1, Ordering::Relaxed);
        Ok(Some(resolved()))
    }

    #[test]
    fn concurrent_path_priming_turns_a_worker_panic_into_an_error() {
        let profile = Layered::new(&layers(""), Utf8PathBuf::from("/project")).expect("profile");
        let keys = vec![vec![0], vec![1]];

        let error = profile
            .prime_keys_with(&keys, |key| {
                assert!(key != &[0], "injected checker-build panic");
                Ok(resolved())
            })
            .expect_err("the worker panic is reported");

        assert!(error.to_string().contains("panicked while reloading"), "{error}");
    }

    #[test]
    fn distinct_override_keys_build_concurrently() {
        let profile = Layered::new(&layers(""), Utf8PathBuf::from("/project")).expect("profile");
        let builders = 16;
        let entered = AtomicUsize::new(0);
        let release = Barrier::new(builders + 1);

        thread::scope(|scope| {
            let workers: Vec<_> = (0..builders)
                .map(|key| {
                    let release = &release;
                    let entered = &entered;
                    let profile = &profile;
                    scope.spawn(move || {
                        profile.resolve_key_with(&vec![key], || {
                            let _previous = entered.fetch_add(1, Ordering::Relaxed);
                            let _released = release.wait();
                            Ok(Some(resolved()))
                        })
                    })
                })
                .collect();
            let _released = release.wait();
            assert_eq!(entered.load(Ordering::Relaxed), builders);
            for worker in workers {
                let _resolved = worker
                    .join()
                    .expect("builder does not panic")
                    .expect("builder succeeds")
                    .expect("builder is not skipped");
            }
        });
    }

    #[test]
    fn a_failed_build_wakes_waiters_and_the_key_can_be_retried() {
        let profile = Layered::new(&layers(""), Utf8PathBuf::from("/project")).expect("profile");
        let builds = AtomicUsize::new(0);
        let (started, builder_started) = mpsc::channel();
        let release = Barrier::new(2);

        thread::scope(|scope| {
            let builder = scope.spawn(|| {
                profile.resolve_key_with(&Vec::new(), || {
                    let _previous = builds.fetch_add(1, Ordering::Relaxed);
                    started.send(()).expect("builder started");
                    let _released = release.wait();
                    Err(Error::Setting {
                        key: String::from("dictionary.language"),
                        detail: String::from("injected failure"),
                    })
                })
            });
            builder_started.recv().expect("builder starts");
            let waiters: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        profile.resolve_key_with(&Vec::new(), || {
                            let _previous = builds.fetch_add(1, Ordering::Relaxed);
                            Ok(Some(resolved()))
                        })
                    })
                })
                .collect();
            profile.wait_for_waiters(&Vec::new(), waiters.len());
            let _released = release.wait();

            let _error = builder
                .join()
                .expect("builder does not panic")
                .expect_err("the injected build fails");
            for waiter in waiters {
                let _resolved = waiter
                    .join()
                    .expect("waiter does not panic")
                    .expect("waiter succeeds")
                    .expect("waiter is not skipped");
            }
        });

        assert_eq!(builds.load(Ordering::Relaxed), 2);
        let _resolved = profile.resolve_key(&Vec::new()).expect("the key remains ready");
    }

    #[test]
    fn a_panicking_build_wakes_waiters_and_the_key_can_be_retried() {
        let profile = Layered::new(&layers(""), Utf8PathBuf::from("/project")).expect("profile");
        let builds = AtomicUsize::new(0);
        let (started, builder_started) = mpsc::channel();
        let release = Barrier::new(2);

        thread::scope(|scope| {
            let builder = scope.spawn(|| {
                profile.resolve_key_with(&Vec::new(), || {
                    let _previous = builds.fetch_add(1, Ordering::Relaxed);
                    started.send(()).expect("builder started");
                    let _released = release.wait();
                    panic!("injected checker-build panic");
                })
            });
            builder_started.recv().expect("builder starts");
            let waiters: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        profile.resolve_key_with(&Vec::new(), || {
                            let _previous = builds.fetch_add(1, Ordering::Relaxed);
                            Ok(Some(resolved()))
                        })
                    })
                })
                .collect();
            profile.wait_for_waiters(&Vec::new(), waiters.len());
            let _released = release.wait();

            let _panic = builder.join().expect_err("the injected build panics");
            for waiter in waiters {
                let _resolved = waiter
                    .join()
                    .expect("waiter does not panic")
                    .expect("waiter succeeds")
                    .expect("waiter is not skipped");
            }
        });

        assert_eq!(builds.load(Ordering::Relaxed), 2);
        let _resolved = profile.resolve_key(&Vec::new()).expect("the key remains ready");
    }

    #[test]
    fn malformed_override_selector_errors_are_compiled_once_and_replayed_per_path() {
        let profile = Layered::new(
            &layers("[[overrides]]\npaths = [\"src/a[b\"]\noptions.min-length = 9\n"),
            Utf8PathBuf::from("/project"),
        )
        .expect("the selector error is held for per-path reporting");
        let first = profile
            .settings_for(Utf8Path::new("/project/src/a.rs"))
            .expect_err("invalid selector");
        let second = profile
            .settings_for(Utf8Path::new("/project/src/b.rs"))
            .expect_err("same compiled invalid selector");

        assert_eq!(first.to_string(), second.to_string());
        assert!(first.to_string().contains("overrides.paths"), "{first}");
    }

    #[test]
    fn a_poisoned_build_cache_recovers_without_poisoning_future_entries() {
        let profile = Layered::new(&layers("[options]\nmin-length = 3\n"), Utf8PathBuf::from("/project")).expect("profile");

        let outcome = thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _guard = profile.built.write().expect("the cache starts out usable");

                    panic!("failing on purpose while the cache is locked");
                })
                .join()
        });
        assert!(outcome.is_err(), "the thread was meant to fail");

        let resolved = profile
            .for_path(Utf8Path::new("/project/src/main.rs"))
            .expect("the cache lock recovers");

        assert_eq!(resolved.config.min_length, 3);
    }

    #[test]
    fn a_settings_cache_a_panicking_thread_left_locked_is_reported_rather_than_panicking_again() {
        // The settings cache is a separate lock from the checker cache, so a thread that panics
        // while resolving settings has to be handled the same way rather than poisoning silently
        // and panicking every caller after it.
        let profile = Layered::new(&layers("[options]\nmin-length = 3\n"), Utf8PathBuf::from("/project")).expect("profile");

        let outcome = thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _guard = profile.settings.lock().expect("the cache starts out usable");

                    panic!("failing on purpose while the settings cache is locked");
                })
                .join()
        });
        assert!(outcome.is_err(), "the thread was meant to fail");

        let error = profile
            .settings_for(Utf8Path::new("/project/src/main.rs"))
            .expect_err("the settings cache is poisoned");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "overrides"), "{error}");
    }
}
