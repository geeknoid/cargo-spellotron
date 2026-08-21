use camino::Utf8Path;

/// Renders a repository path with the separators used by portable text formats.
#[must_use]
#[cfg(not(windows))]
pub(crate) fn portable(path: &Utf8Path) -> String {
    path.as_str().to_owned()
}

#[must_use]
#[cfg(windows)]
pub(crate) fn portable(path: &Utf8Path) -> String {
    use camino::Utf8Component;

    let mut rendered = String::new();

    for component in path.components() {
        match component {
            Utf8Component::RootDir => rendered.push('/'),
            Utf8Component::Prefix(prefix) => rendered.push_str(&prefix.as_str().replace('\\', "/")),
            Utf8Component::CurDir | Utf8Component::ParentDir | Utf8Component::Normal(_) => {
                if !rendered.is_empty() && !rendered.ends_with('/') {
                    rendered.push('/');
                }
                rendered.push_str(component.as_str());
            }
        }
    }

    rendered
}

#[cfg(test)]
mod tests {
    use super::portable;
    use camino::Utf8Path;

    #[cfg(windows)]
    #[test]
    fn windows_separators_become_portable() {
        assert_eq!(portable(Utf8Path::new(r"src\nested\main.rs")), "src/nested/main.rs");
    }

    #[cfg(unix)]
    #[test]
    fn literal_backslashes_in_unix_components_are_preserved() {
        let path = Utf8Path::new(r"src/name\with\backslashes.rs");

        assert_eq!(portable(path), path.as_str());
        assert_eq!(Utf8Path::new(&portable(path)), path);
    }
}
