use crate::Error;
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub(crate) struct ProjectRoot {
    canonical: Utf8PathBuf,
}

impl ProjectRoot {
    pub(crate) fn new(root: &Utf8Path) -> Result<Self, Error> {
        let lexical = absolute_normalized(root).map_err(|source| Error::Io {
            operation: crate::IoOperation::Read,
            path: root.to_owned(),
            source,
        })?;
        let canonical = resolve_existing_prefix(&lexical).map_err(|source| Error::Io {
            operation: crate::IoOperation::Read,
            path: root.to_owned(),
            source,
        })?;

        Ok(Self { canonical })
    }

    pub(crate) fn resolve(&self, setting: &str, supplied: &Utf8Path, base: &Utf8Path) -> Result<Utf8PathBuf, Error> {
        self.resolve_inner(supplied, base).map_err(|()| Error::Setting {
            key: setting.to_owned(),
            detail: format!("the path `{supplied}` must stay inside the project"),
        })
    }

    pub(crate) fn resolve_link(&self, supplied: &str, base: &Utf8Path) -> Option<Utf8PathBuf> {
        self.resolve_inner(Utf8Path::new(supplied), base).ok()
    }

    fn resolve_inner(&self, supplied: &Utf8Path, base: &Utf8Path) -> Result<Utf8PathBuf, ()> {
        let portable = supplied.as_str().replace('\\', "/");
        if is_non_local(&portable) {
            return Err(());
        }

        let supplied = Utf8Path::new(&portable);
        let candidate = if supplied.is_absolute() {
            supplied.to_owned()
        } else {
            base.join(supplied)
        };
        let candidate = normalized_or_unit(&candidate)?;

        let resolved = resolve_existing_prefix(&candidate).map_err(|_error| ())?;
        if !is_inside(&resolved, &self.canonical) {
            return Err(());
        }

        Ok(candidate)
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn normalized_or_unit(path: &Utf8Path) -> Result<Utf8PathBuf, ()> {
    absolute_normalized(path).map_err(|_error| ())
}

fn is_inside(candidate: &Utf8Path, root: &Utf8Path) -> bool {
    candidate.starts_with(root)
}

fn is_non_local(path: &str) -> bool {
    path.starts_with("//")
        || (!cfg!(windows)
            && path
                .as_bytes()
                .get(1)
                .is_some_and(|separator| *separator == b':' && path.as_bytes()[0].is_ascii_alphabetic()))
}

#[expect(
    clippy::option_if_let_else,
    reason = "an explicit match avoids an uncovered compiler-generated closure"
)]
fn absolute_normalized(path: &Utf8Path) -> io::Result<Utf8PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        let current = utf8_path(env::current_dir()?)?;
        current.join(path)
    };

    match normalize(&absolute) {
        Some(normalized) => Ok(normalized),
        None => Err(io::Error::new(io::ErrorKind::InvalidInput, "path escapes its filesystem root")),
    }
}

fn normalize(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let mut normalized = Utf8PathBuf::new();

    for component in path.components() {
        match component {
            Utf8Component::RootDir => normalized.push("/"),
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            component @ (Utf8Component::Prefix(_) | Utf8Component::Normal(_)) => normalized.push(component.as_str()),
        }
    }

    Some(normalized)
}

#[expect(clippy::or_fun_call, reason = "the fallback is unreachable after file_name returned Some")]
fn resolve_existing_prefix(path: &Utf8Path) -> io::Result<Utf8PathBuf> {
    let mut ancestor = path;
    let mut suffix = Vec::new();

    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_metadata) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(name) = ancestor.file_name() else {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "path has no existing ancestor"));
                };
                suffix.push(name.to_owned());
                ancestor = ancestor.parent().unwrap_or(Utf8Path::new(""));
            }
            Err(error) => return Err(error),
        }
    }

    let mut resolved = canonicalize(ancestor)?;
    for part in suffix.iter().rev() {
        resolved.push(part);
    }

    Ok(resolved)
}

fn canonicalize(path: &Utf8Path) -> io::Result<Utf8PathBuf> {
    utf8_path(fs::canonicalize(path)?)
}

// A non-UTF-8 current directory or canonical path cannot be constructed from portable UTF-8 test paths.
#[cfg_attr(coverage_nightly, coverage(off))]
fn utf8_path(path: PathBuf) -> io::Result<Utf8PathBuf> {
    Utf8PathBuf::from_path_buf(path)
        .map_err(|path| io::Error::new(io::ErrorKind::InvalidData, format!("non-UTF-8 path: {}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::{ProjectRoot, absolute_normalized, normalize, resolve_existing_prefix};
    use camino::{Utf8Path, Utf8PathBuf};
    use tempfile::TempDir;

    fn root() -> (TempDir, Utf8PathBuf, ProjectRoot) {
        let guard = TempDir::new().expect("temporary directory");
        let path = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        let root = ProjectRoot::new(&path).expect("project root");
        (guard, path, root)
    }

    #[test]
    fn relative_and_absolute_paths_inside_the_project_are_allowed() {
        let (_guard, path, root) = root();

        assert_eq!(
            root.resolve("test.path", Utf8Path::new("docs/../words.txt"), &path)
                .expect("relative path"),
            path.join("words.txt")
        );
        assert_eq!(
            root.resolve("test.path", &path.join("words.txt"), &path).expect("absolute path"),
            path.join("words.txt")
        );
    }

    #[test]
    fn parent_absolute_and_windows_network_paths_are_refused() {
        let (_guard, path, root) = root();

        for supplied in ["../outside", "/outside", r"C:\outside", r"\\server\share"] {
            assert!(root.resolve("test.path", Utf8Path::new(supplied), &path).is_err(), "{supplied}");
        }
    }

    #[test]
    fn constructor_and_normalization_error_paths_are_reported() {
        let relative = ProjectRoot::new(Utf8Path::new(".")).expect("the current directory is a project root");
        assert!(!format!("{relative:?}").is_empty());

        let _outside = ProjectRoot::new(Utf8Path::new("/../outside")).expect_err("the path escapes its root");
        let _invalid = ProjectRoot::new(Utf8Path::new("invalid\0root")).expect_err("the path is invalid");
        assert!(absolute_normalized(Utf8Path::new("./child")).expect("absolute").is_absolute());
        assert_eq!(normalize(Utf8Path::new("./child")), Some(Utf8PathBuf::from("child")));
        assert_eq!(normalize(Utf8Path::new("a/./b")), Some(Utf8PathBuf::from("a/b")));
        assert_eq!(normalize(Utf8Path::new("../outside")), None);
        let _missing = resolve_existing_prefix(Utf8Path::new("")).expect_err("an empty path has no ancestor");
    }

    #[cfg(windows)]
    #[test]
    fn unicode_case_variants_use_the_filesystem_containment_semantics() {
        let (_guard, path, root) = root();
        let stored = path.join("Äpfel");
        std::fs::create_dir(&stored).expect("Unicode directory");
        let variant = path.join("äpfel");

        let canonical_variant = match std::fs::canonicalize(&variant) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("cannot probe Unicode case handling: {error}"),
        };
        let canonical_stored = std::fs::canonicalize(&stored).expect("stored directory");
        if canonical_variant != canonical_stored {
            return;
        }

        assert_eq!(
            root.resolve("test.path", Utf8Path::new("äpfel/missing.txt"), &path)
                .expect("filesystem-equivalent case variant"),
            variant.join("missing.txt")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cannot_escape_the_project() {
        use std::os::unix::fs::symlink;

        let (_guard, path, root) = root();
        let outside_guard = TempDir::new().expect("outside directory");
        symlink(outside_guard.path(), path.join("escape")).expect("symlink");

        let _error = root
            .resolve("test.path", Utf8Path::new("escape/secret"), &path)
            .expect_err("the symlink must not escape the project");
    }
}
