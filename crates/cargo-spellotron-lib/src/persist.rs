use camino::{Utf8Path, Utf8PathBuf};
use core::sync::atomic::{AtomicU64, Ordering};
use sha2::{Digest as _, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
static REAL_OPERATIONS: RealOperations = RealOperations;

// The staged file is synced before the platform's atomic replacement (renameat + dir fsync on Unix,
// MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH) on Windows). Permissions are copied portably;
// ownership, ACLs, extended attributes, and crash durability beyond what the storage honors are
// not guaranteed.

pub(crate) fn replace(path: &Utf8Path, contents: &[u8]) -> io::Result<()> {
    replace_with(path, contents, &REAL_OPERATIONS)
}

pub(crate) fn create(path: &Utf8Path, contents: &[u8]) -> io::Result<()> {
    create_using(path, |file| file.write_all(contents), || Ok(()), &REAL_OPERATIONS)
}

/// Replaces `path` only when it still contains `expected`.
///
/// Every spellotron writer takes the same persistent external lock, so comparison and replacement
/// are indivisible with respect to other spellotron processes. No portable filesystem API offers
/// a pathname compare-and-swap: a process that ignores the advisory lock can still change the path
/// in the few instructions between the final read and the atomic replacement. The comparison is
/// therefore performed at the latest possible point, after the replacement file is durable and
/// immediately before the platform's atomic replace operation.
pub(crate) fn replace_if_unchanged(path: &Utf8Path, expected: &[u8], contents: &[u8]) -> io::Result<bool> {
    replace_if_unchanged_using(path, expected, contents, || Ok(()), &REAL_OPERATIONS)
}

fn replace_with(path: &Utf8Path, contents: &[u8], operations: &dyn PersistenceOperations) -> io::Result<()> {
    let lock = lock_using(path, operations)?;
    replace_using_locked(&lock, &mut |file| file.write_all(contents), &mut || Ok(()), operations)
}

#[cfg(test)]
fn replace_using<W, C>(path: &Utf8Path, mut write: W, mut before_commit: C, operations: &dyn PersistenceOperations) -> io::Result<()>
where
    W: FnMut(&mut File) -> io::Result<()>,
    C: FnMut() -> io::Result<()>,
{
    let lock = lock_using(path, operations)?;
    replace_using_locked(&lock, &mut write, &mut before_commit, operations)
}

fn replace_using_locked(
    lock: &DestinationLock,
    write: &mut dyn FnMut(&mut File) -> io::Result<()>,
    before_commit: &mut dyn FnMut() -> io::Result<()>,
    operations: &dyn PersistenceOperations,
) -> io::Result<()> {
    let path = &lock.path;
    let (temporary, mut file) = temporary(path)?;
    let cleanup = Cleanup(temporary.clone());

    write(&mut file)?;
    preserve_permissions(path, &file)?;
    durable(&mut file, operations)?;
    drop(file);
    before_commit()?;
    operations.atomic_replace(temporary.as_std_path(), path.as_std_path())?;
    drop(cleanup);

    Ok(())
}

fn replace_if_unchanged_using<C>(
    path: &Utf8Path,
    expected: &[u8],
    contents: &[u8],
    mut before_revalidate: C,
    operations: &dyn PersistenceOperations,
) -> io::Result<bool>
where
    C: FnMut() -> io::Result<()>,
{
    let lock = lock_using(path, operations)?;
    let path = &lock.path;
    let (temporary, mut file) = temporary(path)?;
    let cleanup = Cleanup(temporary.clone());

    file.write_all(contents)?;
    preserve_permissions(path, &file)?;
    durable(&mut file, operations)?;
    drop(file);

    before_revalidate()?;
    if fs::read(path)? != expected {
        return Ok(false);
    }

    operations.atomic_replace(temporary.as_std_path(), path.as_std_path())?;
    drop(cleanup);

    Ok(true)
}

fn create_using<W, C>(path: &Utf8Path, mut write: W, mut before_commit: C, operations: &dyn PersistenceOperations) -> io::Result<()>
where
    W: FnMut(&mut File) -> io::Result<()>,
    C: FnMut() -> io::Result<()>,
{
    let lock = lock_using(path, operations)?;
    create_using_locked(&lock, &mut write, &mut before_commit, operations)
}

fn create_using_locked(
    lock: &DestinationLock,
    write: &mut dyn FnMut(&mut File) -> io::Result<()>,
    before_commit: &mut dyn FnMut() -> io::Result<()>,
    operations: &dyn PersistenceOperations,
) -> io::Result<()> {
    let path = &lock.path;
    let (temporary, mut file) = temporary(path)?;
    let cleanup = Cleanup(temporary.clone());

    write(&mut file)?;
    durable(&mut file, operations)?;
    drop(file);
    before_commit()?;

    operations.atomic_create(temporary.as_std_path(), path.as_std_path())?;
    drop(cleanup);

    Ok(())
}

#[derive(Debug)]
pub(crate) struct DestinationLock {
    path: Utf8PathBuf,
    _file: File,
}

impl DestinationLock {
    pub(crate) fn replace(&self, contents: &[u8]) -> io::Result<()> {
        replace_using_locked(self, &mut |file| file.write_all(contents), &mut || Ok(()), &REAL_OPERATIONS)
    }
}

pub(crate) fn lock(path: &Utf8Path) -> io::Result<DestinationLock> {
    lock_using(path, &REAL_OPERATIONS)
}

fn lock_using(path: &Utf8Path, operations: &dyn PersistenceOperations) -> io::Result<DestinationLock> {
    let lock_path = lock_path(path)?;
    let file = operations.open_lock(&lock_path)?;
    operations.acquire_lock(&file)?;

    Ok(DestinationLock {
        path: path.to_owned(),
        _file: file,
    })
}

/// A stable lock outside the destination tree, keyed by the destination's canonical identity.
///
/// Lock files remain in this process-wide directory so that dropping one lock can never let a
/// contender create and lock a different inode at the same name. Repository trees therefore stay
/// clean while processes running as the same Unix user converge on one advisory lock per
/// destination. Private namespaces intentionally do not claim to coordinate distinct Unix users.
fn lock_path(path: &Utf8Path) -> io::Result<PathBuf> {
    let identity = destination_identity(path)?;
    lock_path_from(&identity, dirs::cache_dir(), &std::env::temp_dir())
}

fn lock_path_from(identity: &Path, cache: Option<PathBuf>, temporary: &Path) -> io::Result<PathBuf> {
    let configured = cache.map(|cache| cache.join("spellotron").join("locks"));
    let directory = match configured {
        Some(directory) if secure_lock_directory(&directory).is_ok() => directory,
        Some(_) | None => {
            let directory = fallback_lock_directory(identity, temporary);
            secure_lock_directory(&directory)?;
            directory
        }
    };

    let text = identity.to_string_lossy().into_owned();
    #[cfg(windows)]
    let text = text.replace('\\', "/").to_lowercase();
    let digest = Sha256::digest(text.as_bytes());

    Ok(directory.join(format!("{digest:x}.lock")))
}

fn fallback_lock_directory(identity: &Path, temporary: &Path) -> PathBuf {
    let repository = identity.parent().unwrap_or(identity).to_string_lossy();
    let mut namespace = Sha256::new();
    #[cfg(unix)]
    {
        namespace.update(effective_uid().to_le_bytes());
    }
    #[cfg(not(unix))]
    {
        namespace.update(std::env::var_os("USERNAME").unwrap_or_default().to_string_lossy().as_bytes());
    }
    namespace.update(repository.as_bytes());

    temporary.join(format!("spellotron-locks-{:x}", namespace.finalize()))
}

fn secure_lock_directory(directory: &Path) -> io::Result<()> {
    fs::create_dir_all(directory)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let metadata = fs::symlink_metadata(directory)?;
        let expected_uid = effective_uid();
        if !private_lock_directory_is_owned_by(metadata.is_dir(), metadata.file_type().is_symlink(), metadata.uid(), expected_uid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "persistence lock directory is not private to the effective user",
            ));
        }
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }

    Ok(())
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(unix)]
const fn private_lock_directory_is_owned_by(is_directory: bool, is_symlink: bool, owner_uid: u32, effective_uid: u32) -> bool {
    is_directory && !is_symlink && owner_uid == effective_uid
}

fn destination_identity(path: &Utf8Path) -> io::Result<PathBuf> {
    let Some(name) = path.file_name() else {
        return fs::canonicalize(path).and_then(normalize_destination_identity);
    };

    match fs::canonicalize(path) {
        Ok(identity) => return normalize_destination_identity(identity),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let parent = match path.parent() {
        Some(parent) if !parent.as_str().is_empty() => parent,
        _ => Utf8Path::new("."),
    };
    let parent = fs::canonicalize(parent)?;

    #[cfg(unix)]
    {
        let case_insensitive = filesystem_is_case_insensitive(&parent)?;
        Ok(identity_in_parent(&parent, name.as_ref(), case_insensitive))
    }

    #[cfg(not(unix))]
    {
        Ok(parent.join(name))
    }
}

fn normalize_destination_identity(identity: PathBuf) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let Some(name) = identity.file_name() else {
            return Ok(identity);
        };
        let parent = identity.parent().expect("canonical paths with a final component have a parent");
        let case_insensitive = filesystem_is_case_insensitive(parent)?;
        Ok(identity_in_parent(parent, name, case_insensitive))
    }

    #[cfg(not(unix))]
    {
        Ok(identity)
    }
}

#[cfg(unix)]
fn identity_in_parent(parent: &Path, name: &std::ffi::OsStr, case_insensitive: bool) -> PathBuf {
    if case_insensitive {
        parent.join(name.to_string_lossy().to_lowercase())
    } else {
        parent.join(name)
    }
}

#[cfg(unix)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn filesystem_is_case_insensitive(directory: &Path) -> io::Result<bool> {
    let probe = tempfile::Builder::new().prefix(".spellotron-case-probe-a").tempfile_in(directory)?;
    let alias = probe.path().with_file_name(
        probe
            .path()
            .file_name()
            .expect("tempfile names always have a final component")
            .to_string_lossy()
            .to_uppercase(),
    );

    match fs::metadata(alias) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn temporary(path: &Utf8Path) -> io::Result<(Utf8PathBuf, File)> {
    let mut numbers = (0..100).map(|_| NEXT_TEMP.fetch_add(1, Ordering::Relaxed));
    temporary_with(path, &mut numbers)
}

#[expect(clippy::or_fun_call, reason = "constructing a borrowed path is allocation-free")]
fn temporary_with(path: &Utf8Path, numbers: &mut dyn Iterator<Item = u64>) -> io::Result<(Utf8PathBuf, File)> {
    let parent = path.parent().unwrap_or(Utf8Path::new("."));
    let name = path.file_name().unwrap_or("file");

    for number in numbers {
        let candidate = parent.join(format!(".{name}.spellotron-{}-{number}", process::id()));
        let opened = OpenOptions::new().write(true).create_new(true).open(&candidate);

        match opened {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not reserve a sibling temporary file",
    ))
}

fn durable(file: &mut File, operations: &dyn PersistenceOperations) -> io::Result<()> {
    operations.flush_staged(file)?;
    operations.sync_staged(file)
}

fn preserve_permissions(path: &Utf8Path, file: &File) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(metadata) => file.set_permissions(metadata.permissions()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(any(unix, windows))]
fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    atomicwrites::replace_atomic(source, destination)
}

#[cfg(not(any(unix, windows)))]
fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

#[cfg(any(unix, windows))]
fn atomic_create(source: &Path, destination: &Path) -> io::Result<()> {
    atomicwrites::move_atomic(source, destination)
}

trait PersistenceOperations {
    fn open_lock(&self, path: &Path) -> io::Result<File>;
    fn acquire_lock(&self, file: &File) -> io::Result<()>;
    fn flush_staged(&self, file: &mut File) -> io::Result<()>;
    fn sync_staged(&self, file: &File) -> io::Result<()>;
    fn atomic_replace(&self, source: &Path, destination: &Path) -> io::Result<()>;
    fn atomic_create(&self, source: &Path, destination: &Path) -> io::Result<()>;
}

#[derive(Debug)]
struct RealOperations;

impl PersistenceOperations for RealOperations {
    fn open_lock(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)
    }

    fn acquire_lock(&self, file: &File) -> io::Result<()> {
        file.lock()
    }

    fn flush_staged(&self, file: &mut File) -> io::Result<()> {
        file.flush()
    }

    fn sync_staged(&self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    fn atomic_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
        atomic_replace(source, destination)
    }

    fn atomic_create(&self, source: &Path, destination: &Path) -> io::Result<()> {
        atomic_create(source, destination)
    }
}

#[cfg(not(any(unix, windows)))]
fn atomic_create(source: &Path, destination: &Path) -> io::Result<()> {
    fs::hard_link(source, destination)?;
    fs::remove_file(source)
}

struct Cleanup(Utf8PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ignored = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::identity_in_parent;
    use super::{
        PersistenceOperations, REAL_OPERATIONS, atomic_create, atomic_replace, create, create_using, destination_identity,
        fallback_lock_directory, lock, lock_path, lock_path_from, preserve_permissions, replace, replace_if_unchanged,
        replace_if_unchanged_using, replace_using, replace_with, secure_lock_directory, temporary_with,
    };
    #[cfg(unix)]
    use super::{effective_uid, private_lock_directory_is_owned_by};
    use camino::Utf8PathBuf;
    use core::time::Duration;
    use std::env;
    use std::ffi::OsStr;
    use std::fs;
    use std::io::{self, Write as _};
    use std::path::{Path, PathBuf};
    use std::process::{self, Command};
    use std::sync::mpsc;
    use std::thread;
    use tempfile::TempDir;

    fn path(guard: &TempDir) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(guard.path().join("destination")).expect("a UTF-8 path")
    }

    fn test_volume_is_case_insensitive(guard: &TempDir) -> bool {
        let mixed_case = guard.path().join("SpellotronCaseProbe");
        let lowercase = guard.path().join("spellotroncaseprobe");
        fs::write(&mixed_case, b"probe").expect("case-sensitivity probe");
        let insensitive = lowercase.exists();
        fs::remove_file(mixed_case).expect("case-sensitivity probe cleanup");
        insensitive
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Failure {
        OpenLock,
        AcquireLock,
        FlushStaged,
        SyncStaged,
        AtomicCreate,
        AtomicReplace,
    }

    #[derive(Debug)]
    struct FailingOperations(Failure);

    impl FailingOperations {
        fn error(&self, operation: Failure) -> io::Result<()> {
            if self.0 == operation {
                Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    format!("injected {operation:?} failure"),
                ))
            } else {
                Ok(())
            }
        }
    }

    impl PersistenceOperations for FailingOperations {
        fn open_lock(&self, path: &Path) -> io::Result<fs::File> {
            self.error(Failure::OpenLock)?;
            REAL_OPERATIONS.open_lock(path)
        }

        fn acquire_lock(&self, file: &fs::File) -> io::Result<()> {
            self.error(Failure::AcquireLock)?;
            REAL_OPERATIONS.acquire_lock(file)
        }

        fn flush_staged(&self, file: &mut fs::File) -> io::Result<()> {
            self.error(Failure::FlushStaged)?;
            REAL_OPERATIONS.flush_staged(file)
        }

        fn sync_staged(&self, file: &fs::File) -> io::Result<()> {
            self.error(Failure::SyncStaged)?;
            REAL_OPERATIONS.sync_staged(file)
        }

        fn atomic_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
            self.error(Failure::AtomicReplace)?;
            atomic_replace(source, destination)
        }

        fn atomic_create(&self, source: &Path, destination: &Path) -> io::Result<()> {
            self.error(Failure::AtomicCreate)?;
            atomic_create(source, destination)
        }
    }

    fn assert_injected(error: &io::Error, operation: Failure) {
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(error.to_string(), format!("injected {operation:?} failure"));
    }

    fn assert_no_staged_file(guard: &TempDir) {
        let staged = fs::read_dir(guard.path())
            .expect("directory")
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(".destination.spellotron-"))
            .collect::<Vec<_>>();
        assert!(staged.is_empty(), "staged siblings remain: {staged:?}");
    }

    #[test]
    fn non_failing_atomic_operation_wrappers_delegate_to_the_platform() {
        let guard = TempDir::new().expect("a temporary directory");
        let replaced = guard.path().join("replaced");
        let replacement = guard.path().join("replacement");
        fs::write(&replaced, "old").expect("old destination");
        fs::write(&replacement, "new").expect("replacement");

        FailingOperations(Failure::OpenLock)
            .atomic_replace(&replacement, &replaced)
            .expect("replacement delegates");
        assert_eq!(fs::read_to_string(&replaced).expect("readable"), "new");

        let created = guard.path().join("created");
        let creation = guard.path().join("creation");
        fs::write(&creation, "created").expect("creation source");
        FailingOperations(Failure::OpenLock)
            .atomic_create(&creation, &created)
            .expect("creation delegates");
        assert_eq!(fs::read_to_string(created).expect("readable"), "created");
    }

    #[test]
    fn a_failed_replacement_preserves_the_old_file() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");
        let before_commit = || Ok(());
        before_commit().expect("the injected commit hook succeeds");

        let error = replace_using(
            &destination,
            |file| {
                file.write_all(b"partial")?;
                Err(io::Error::new(io::ErrorKind::WriteZero, "injected failure"))
            },
            before_commit,
            &REAL_OPERATIONS,
        )
        .expect_err("the write fails");

        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
        assert_no_staged_file(&guard);
    }

    #[test]
    fn exclusive_creation_preserves_a_competing_destination() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);

        let error = create_using(
            &destination,
            |file| file.write_all(b"ours"),
            || {
                fs::write(&destination, "theirs")?;
                Ok(())
            },
            &REAL_OPERATIONS,
        )
        .expect_err("the competing file wins");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "theirs");
    }

    #[test]
    fn a_pre_commit_failure_preserves_the_old_file() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");

        let error = replace_using(
            &destination,
            |file| file.write_all(b"new"),
            || Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected pre-commit failure")),
            &REAL_OPERATIONS,
        )
        .expect_err("the commit is refused");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
    }

    #[test]
    fn exhausting_sibling_names_is_an_explicit_error() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        let occupied = guard.path().join(format!(".destination.spellotron-{}-0", process::id()));
        fs::write(occupied, "occupied").expect("written");

        let mut numbers = (0..100).map(|_| 0);
        let error = temporary_with(&destination, &mut numbers).expect_err("every candidate collides");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(error.to_string().contains("reserve a sibling"));
    }

    #[test]
    fn an_unusable_temporary_directory_reports_its_open_error() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard).parent().expect("parent").join("missing/destination");
        let mut numbers = core::iter::once(0);

        let error = temporary_with(&destination, &mut numbers).expect_err("the parent is absent");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn permission_metadata_errors_are_not_treated_as_an_absent_destination() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");
        let file = fs::File::open(&destination).expect("open");

        let error = preserve_permissions(camino::Utf8Path::new("\0"), &file).expect_err("the path is invalid");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_bare_relative_destination_is_keyed_in_the_current_directory() {
        let identity = destination_identity(camino::Utf8Path::new("destination")).expect("identity");

        assert_eq!(identity, env::current_dir().expect("current directory").join("destination"));
    }

    #[test]
    fn destination_identity_propagates_invalid_path_errors() {
        let error = destination_identity(camino::Utf8Path::new("\0")).expect_err("the path is invalid");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn existing_case_aliases_share_a_lock_identity() {
        let guard = TempDir::new().expect("a temporary directory");
        if !test_volume_is_case_insensitive(&guard) {
            return;
        }

        let mixed_case = guard.path().join("Destination");
        let lowercase = guard.path().join("destination");
        fs::write(&mixed_case, b"contents").expect("destination");

        assert_eq!(
            destination_identity(camino::Utf8Path::from_path(&mixed_case).expect("a UTF-8 mixed-case destination"))
                .expect("mixed-case identity"),
            destination_identity(camino::Utf8Path::from_path(&lowercase).expect("a UTF-8 lowercase destination"))
                .expect("lowercase identity")
        );
    }

    #[cfg(unix)]
    #[test]
    fn destination_identity_folds_only_on_case_insensitive_unix_filesystems() {
        let parent = Path::new("/parent");
        let name = OsStr::new("Destination");

        assert_eq!(identity_in_parent(parent, name, false), Path::new("/parent/Destination"));
        assert_eq!(identity_in_parent(parent, name, true), Path::new("/parent/destination"));
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn nonexistent_case_aliases_share_a_lock_hash_on_case_insensitive_filesystems() {
        let guard = TempDir::new().expect("a temporary directory");
        if !test_volume_is_case_insensitive(&guard) {
            return;
        }

        let mixed_case = Utf8PathBuf::from_path_buf(guard.path().join("MissingDestination")).expect("a UTF-8 path");
        let lowercase = Utf8PathBuf::from_path_buf(guard.path().join("missingdestination")).expect("a UTF-8 path");
        let cache = guard.path().join("cache");
        let temporary = guard.path().join("temporary");
        fs::create_dir(&temporary).expect("fallback temporary directory");
        let mixed_identity = destination_identity(&mixed_case).expect("mixed-case identity");
        let lowercase_identity = destination_identity(&lowercase).expect("lowercase identity");

        assert_eq!(
            lock_path_from(&mixed_identity, Some(cache.clone()), &temporary).expect("mixed-case lock"),
            lock_path_from(&lowercase_identity, Some(cache), &temporary).expect("lowercase lock")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_filesystem_root_is_its_own_destination_identity() {
        assert_eq!(
            destination_identity(camino::Utf8Path::new("/")).expect("identity"),
            PathBuf::from("/")
        );
    }

    #[test]
    fn compare_before_replace_reports_a_missing_destination() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);

        let error = replace_if_unchanged(&destination, b"old", b"new").expect_err("the destination is absent");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_change_at_the_last_precommit_hook_is_not_overwritten() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");

        let unchanged = replace_if_unchanged_using(
            &destination,
            b"old",
            b"ours",
            || fs::write(&destination, "theirs"),
            &REAL_OPERATIONS,
        )
        .expect("the final comparison succeeds");

        assert!(!unchanged);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "theirs");
    }

    #[test]
    fn every_persistence_entrypoint_waits_for_the_destination_lock() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");
        let held = lock(&destination).expect("the first writer holds the lock");
        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();

        thread::scope(|scope| {
            let worker_path = destination.clone();
            let worker = scope.spawn(move || {
                started_tx.send(()).expect("the coordinator is waiting");
                let result = replace(&worker_path, b"new");
                finished_tx.send(()).expect("the coordinator is waiting");
                result
            });

            started_rx.recv().expect("the second writer started");
            assert!(
                finished_rx.recv_timeout(Duration::from_millis(100)).is_err(),
                "the second writer passed the destination lock"
            );

            drop(held);
            finished_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the second writer finishes");
            worker.join().expect("the writer did not panic").expect("the replacement succeeds");
        });

        assert_eq!(fs::read_to_string(&destination).expect("readable"), "new");
    }

    #[test]
    fn external_destination_locks_serialize_processes() {
        const CHILD: &str = "SPELLTRON_PERSIST_LOCK_CHILD";
        const PATH: &str = "SPELLTRON_PERSIST_LOCK_PATH";
        const READY: &str = "SPELLTRON_PERSIST_LOCK_READY";
        const ACQUIRED: &str = "SPELLTRON_PERSIST_LOCK_ACQUIRED";
        const RELEASED: &str = "SPELLTRON_PERSIST_LOCK_RELEASED";

        if env::var_os(CHILD).is_some() {
            let destination = Utf8PathBuf::from(env::var(PATH).expect("destination path"));
            let ready = env::var(READY).expect("ready path");
            let acquired = env::var(ACQUIRED).expect("acquired path");
            let released = env::var(RELEASED).expect("released path");
            fs::write(&ready, b"ready").expect("the child announces itself");
            let _held = lock(&destination).expect("the child acquires the lock");
            // The child must not have acquired before the parent released.
            assert!(
                PathBuf::from(&released).exists(),
                "the child acquired the lock before the parent released it"
            );
            fs::write(acquired, b"acquired").expect("the child announces acquisition");

            return;
        }

        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, b"old").expect("destination");
        let ready = guard.path().join("ready");
        let acquired = guard.path().join("acquired");
        let released = guard.path().join("released");
        let held = lock(&destination).expect("the parent holds the lock");
        let mut child = Command::new(env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "persist::tests::external_destination_locks_serialize_processes",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(PATH, destination.as_str())
            .env(READY, &ready)
            .env(ACQUIRED, &acquired)
            .env(RELEASED, &released)
            .spawn()
            .expect("the child starts");

        for _ in 0..500 {
            if ready.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists(), "the child reached the lock");
        // The child has written its ready marker. It is now blocked on lock acquisition.
        // Assert the ordering: acquired must not exist yet.
        assert!(!acquired.exists(), "the child acquired the lock while the parent still holds it");
        // Write the release marker, then drop the lock.
        fs::write(&released, b"released").expect("the parent announces release");
        drop(held);
        let status = child.wait().expect("the child exits");
        assert!(status.success(), "the child test failed");
        assert!(acquired.exists(), "the child acquired the released lock");
    }

    #[test]
    fn replacing_a_directory_reports_the_commit_failure() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::create_dir(&destination).expect("directory");

        let error = replace_using(&destination, |file| file.write_all(b"new"), || Ok(()), &REAL_OPERATIONS)
            .expect_err("a file cannot replace a directory");

        assert!([io::ErrorKind::IsADirectory, io::ErrorKind::PermissionDenied].contains(&error.kind()));
    }

    #[test]
    fn public_persistence_helpers_cover_create_replace_and_compare() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);

        create(&destination, b"one").expect("created");
        assert!(replace_if_unchanged(&destination, b"one", b"two").expect("compared"));
        replace(&destination, b"three").expect("replaced");

        assert_eq!(fs::read(&destination).expect("readable"), b"three");
        assert_eq!(
            fs::read_dir(guard.path()).expect("directory").flatten().count(),
            1,
            "no lock or staging artifact is left beside the destination"
        );
        assert!(!lock_path(&destination).expect("lock path").starts_with(guard.path()));
    }

    #[test]
    fn a_missing_user_cache_uses_a_secure_external_fallback_lock() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("writable destination");
        let fallback = guard.path().join("system-temp");
        fs::create_dir(&fallback).expect("system temporary directory");
        let identity = destination_identity(&destination).expect("canonical destination");

        let lock = lock_path_from(&identity, None, &fallback).expect("fallback lock path");

        assert!(
            lock.parent()
                .and_then(Path::file_name)
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.starts_with("spellotron-locks-"))
        );
        assert_ne!(lock.parent(), destination.parent().map(camino::Utf8Path::as_std_path));
        assert_eq!(lock.extension().and_then(|value| value.to_str()), Some("lock"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            assert_eq!(
                fs::metadata(lock.parent().expect("lock directory"))
                    .expect("lock directory metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn an_inaccessible_configured_cache_uses_the_same_fallback_namespace_as_no_cache() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("writable destination");
        let temporary = guard.path().join("system-temp");
        fs::create_dir(&temporary).expect("system temporary directory");
        let cache = guard.path().join("configured-cache");
        fs::create_dir(&cache).expect("configured cache");
        fs::write(cache.join("spellotron"), "not a directory").expect("inaccessible cache namespace");
        let identity = destination_identity(&destination).expect("canonical destination");

        let configured = lock_path_from(&identity, Some(cache), &temporary).expect("fallback from configured cache");
        let absent = lock_path_from(&identity, None, &temporary).expect("fallback without configured cache");

        assert_eq!(configured, absent, "all processes must converge on the fallback lock");
        assert!(configured.starts_with(&temporary));
    }

    #[test]
    fn fallback_locks_from_an_inaccessible_cache_serialize_processes() {
        const CHILD: &str = "SPELLTRON_PERSIST_FALLBACK_CHILD";
        const IDENTITY: &str = "SPELLTRON_PERSIST_FALLBACK_IDENTITY";
        const CACHE: &str = "SPELLTRON_PERSIST_FALLBACK_CACHE";
        const TEMPORARY: &str = "SPELLTRON_PERSIST_FALLBACK_TEMPORARY";
        const READY: &str = "SPELLTRON_PERSIST_FALLBACK_READY";
        const ACQUIRED: &str = "SPELLTRON_PERSIST_FALLBACK_ACQUIRED";
        const RELEASED: &str = "SPELLTRON_PERSIST_FALLBACK_RELEASED";

        if env::var_os(CHILD).is_some() {
            let identity = PathBuf::from(env::var(IDENTITY).expect("identity"));
            let cache = PathBuf::from(env::var(CACHE).expect("cache"));
            let temporary = PathBuf::from(env::var(TEMPORARY).expect("temporary"));
            let ready = env::var(READY).expect("ready");
            let acquired = env::var(ACQUIRED).expect("acquired");
            let released = env::var(RELEASED).expect("released");
            let lock_path = lock_path_from(&identity, Some(cache), &temporary).expect("child fallback path");
            fs::write(&ready, b"ready").expect("the child announces itself");
            let file = REAL_OPERATIONS.open_lock(&lock_path).expect("child lock file");
            REAL_OPERATIONS.acquire_lock(&file).expect("child acquires fallback lock");
            // The child must not have acquired before the parent released.
            assert!(
                PathBuf::from(&released).exists(),
                "the child acquired the fallback lock before the parent released it"
            );
            fs::write(acquired, b"acquired").expect("the child announces acquisition");

            return;
        }

        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("writable destination");
        let identity = destination_identity(&destination).expect("canonical destination");
        let cache = guard.path().join("configured-cache");
        fs::create_dir(&cache).expect("configured cache");
        fs::write(cache.join("spellotron"), "not a directory").expect("inaccessible cache namespace");
        let temporary = guard.path().join("system-temp");
        fs::create_dir(&temporary).expect("system temporary directory");
        let ready = guard.path().join("ready");
        let acquired = guard.path().join("acquired");
        let released = guard.path().join("released");
        let lock_path = lock_path_from(&identity, Some(cache.clone()), &temporary).expect("parent fallback path");
        let held = REAL_OPERATIONS.open_lock(&lock_path).expect("parent lock file");
        REAL_OPERATIONS.acquire_lock(&held).expect("parent acquires fallback lock");
        let mut child = Command::new(env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "persist::tests::fallback_locks_from_an_inaccessible_cache_serialize_processes",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(IDENTITY, &identity)
            .env(CACHE, &cache)
            .env(TEMPORARY, &temporary)
            .env(READY, &ready)
            .env(ACQUIRED, &acquired)
            .env(RELEASED, &released)
            .spawn()
            .expect("the child starts");

        for _ in 0..500 {
            if ready.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists(), "the child selected its lock");
        // The child has written its ready marker. It is now blocked on lock acquisition.
        assert!(
            !acquired.exists(),
            "the child acquired the fallback lock while the parent still holds it"
        );
        // Write the release marker, then drop the lock.
        fs::write(&released, b"released").expect("the parent announces release");
        drop(held);
        let status = child.wait().expect("the child exits");
        assert!(status.success(), "the child test failed");
        assert!(acquired.exists(), "the child acquired the released fallback lock");
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_configured_lock_path_falls_back_securely() {
        use std::os::unix::fs::PermissionsExt as _;

        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("writable destination");
        let temporary = guard.path().join("system-temp");
        fs::create_dir(&temporary).expect("system temporary directory");
        let cache = guard.path().join("configured-cache");
        let spellotron = cache.join("spellotron");
        fs::create_dir_all(&spellotron).expect("configured cache namespace");
        fs::set_permissions(&spellotron, fs::Permissions::from_mode(0o500)).expect("read-only cache namespace");
        let identity = destination_identity(&destination).expect("canonical destination");

        let selected = lock_path_from(&identity, Some(cache), &temporary).expect("a usable lock namespace");

        assert!(selected.starts_with(&temporary));
        fs::set_permissions(spellotron, fs::Permissions::from_mode(0o700)).expect("restore cleanup access");
    }

    #[cfg(unix)]
    #[test]
    fn private_lock_ownership_uses_the_effective_user_not_the_destination_owner() {
        let effective = effective_uid();
        let different_destination_owner = effective.wrapping_add(1);

        assert!(private_lock_directory_is_owned_by(true, false, effective, effective));
        assert!(!private_lock_directory_is_owned_by(
            true,
            false,
            different_destination_owner,
            effective
        ));
        assert!(!private_lock_directory_is_owned_by(false, false, effective, effective));
        assert!(!private_lock_directory_is_owned_by(true, true, effective, effective));
    }

    #[cfg(unix)]
    #[test]
    fn fallback_lock_directory_rejects_a_symlinked_namespace() {
        use std::os::unix::fs::symlink;

        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("destination");
        let temporary = guard.path().join("system-temp");
        fs::create_dir(&temporary).expect("system temporary directory");
        let identity = destination_identity(&destination).expect("canonical destination");
        let directory = fallback_lock_directory(&identity, &temporary);
        fs::create_dir_all(directory.parent().expect("namespace parent")).expect("namespace parent");
        symlink(guard.path(), &directory).expect("hostile namespace symlink");

        let error = secure_lock_directory(&directory).expect_err("symlink is rejected");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn lock_open_and_acquisition_failures_are_propagated_exactly() {
        for operation in [Failure::OpenLock, Failure::AcquireLock] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "old").expect("written");

            let error = replace_with(&destination, b"new", &FailingOperations(operation)).expect_err("the lock fails");

            assert_injected(&error, operation);
            assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
            assert_no_staged_file(&guard);
        }
    }

    #[test]
    fn staged_flush_and_sync_failures_preserve_and_clean_up() {
        for operation in [Failure::FlushStaged, Failure::SyncStaged] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "old").expect("written");

            let error = replace_with(&destination, b"new", &FailingOperations(operation)).expect_err("durability fails");

            assert_injected(&error, operation);
            assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
            assert_no_staged_file(&guard);
        }
    }

    #[test]
    fn atomic_create_failure_leaves_no_destination_or_staged_file() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);

        let error = create_using(
            &destination,
            |file| file.write_all(b"new"),
            || Ok(()),
            &FailingOperations(Failure::AtomicCreate),
        )
        .expect_err("atomic creation fails");

        assert_injected(&error, Failure::AtomicCreate);
        assert!(!destination.exists());
        assert_no_staged_file(&guard);
    }

    #[test]
    fn atomic_replace_failure_preserves_destination_and_cleans_up() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");

        let error = replace_with(&destination, b"new", &FailingOperations(Failure::AtomicReplace)).expect_err("atomic replacement fails");

        assert_injected(&error, Failure::AtomicReplace);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
        assert_no_staged_file(&guard);
    }

    #[cfg(unix)]
    #[test]
    fn replacement_preserves_unix_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o640)).expect("permissions set");

        replace(&destination, b"new").expect("replaced");

        assert_eq!(fs::metadata(&destination).expect("metadata").permissions().mode() & 0o777, 0o640);
    }

    #[cfg(windows)]
    #[test]
    fn replacement_overwrites_an_existing_windows_destination() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");

        replace(&destination, b"new").expect("Windows replacement succeeds");

        assert_eq!(fs::read(&destination).expect("readable"), b"new");
    }
}
