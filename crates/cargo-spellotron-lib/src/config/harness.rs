//! Helpers shared by the tests of the configuration modules.

use camino::Utf8PathBuf;
use std::env;
use std::process::Command;
use tempfile::TempDir;

/// Set in the child process of the test that needs a home directory of its own.
const NESTED: &str = "SPELLTRON_TEST_NESTED_RUN";

pub(crate) fn temp() -> (TempDir, Utf8PathBuf) {
    let directory = TempDir::new().expect("a temporary directory");
    let path = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("a UTF-8 path");

    (directory, path)
}

/// Runs `test` again in a child process whose home directory is one the test made.
///
/// Returns whether the child has been run, in which case the caller is the parent and has
/// nothing left to do. The user's configuration directory is not somewhere a process gets to
/// choose, so a test that touches the layers built from it would otherwise read — or write —
/// the word list of whoever ran it.
pub(crate) fn in_a_home_of_its_own(test: &str) -> bool {
    if env::var_os(NESTED).is_some_and(|marker| marker == test) {
        return false;
    }

    let (_guard, home) = temp();
    let binary = env::current_exe().expect("the running test binary");

    let output = Command::new(binary)
        .args(["--exact", test, "--nocapture"])
        .env_remove(NESTED)
        .env(NESTED, test)
        .env("HOME", home.as_str())
        .env("XDG_CONFIG_HOME", home.as_str())
        .env("APPDATA", home.as_str())
        .output()
        .expect("the test binary runs");

    let report = String::from_utf8_lossy(&output.stdout).into_owned();
    let complaints = String::from_utf8_lossy(&output.stderr).into_owned();

    assert!(output.status.success(), "the child failed: {report}{complaints}");
    assert!(
        report.contains("1 passed"),
        "the child run must have found and passed the test: {report}"
    );

    true
}

#[cfg(test)]
mod tests {
    use super::NESTED;
    use std::env;
    use std::process::Command;

    #[test]
    fn an_ambient_nested_marker_cannot_bypass_parent_orchestration() {
        let test = "config::user::tests::a_personal_word_list_is_a_layer_of_its_own";
        let output = Command::new(env::current_exe().expect("the test binary"))
            .args(["--exact", test, "--nocapture"])
            .env(NESTED, "ambient")
            .output()
            .expect("the parent run starts");
        let report = String::from_utf8_lossy(&output.stdout);
        let complaints = String::from_utf8_lossy(&output.stderr);

        assert!(output.status.success(), "the parent-and-child run failed:\n{report}{complaints}");
        assert!(report.contains("1 passed"), "the parent test did not run:\n{report}");
    }
}
