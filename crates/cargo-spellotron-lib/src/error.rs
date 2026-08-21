use crate::sanitize;
use camino::Utf8PathBuf;
use core::error;
use core::fmt::{self, Display, Formatter};
use std::io;

/// The I/O operation that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IoOperation {
    /// Reading a file.
    Read,
    /// Writing or creating a file.
    Write,
    /// Durably replacing an existing file.
    Replace,
    /// Writing command output.
    Output,
    /// Reading interactive input.
    Input,
}

impl Display for IoOperation {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Replace => "replace",
            Self::Output => "write to",
            Self::Input => "read from",
        })
    }
}

/// Everything the tool can fail at, phrased as the person who has to fix it would phrase it.
///
/// Every variant carries the path it was working on. A message that says what went wrong but not
/// where is a message that turns a five-second fix into a search, and configuration errors are
/// exactly the errors that arrive when someone is already annoyed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A file could not be read or written.
    Io {
        /// The operation attempted.
        operation: IoOperation,

        /// The file being worked on.
        path: Utf8PathBuf,

        /// What the operating system said.
        source: io::Error,
    },

    /// A configuration file could not be parsed.
    Config {
        /// The offending file.
        path: Utf8PathBuf,

        /// What was wrong with it, including the line, from the TOML parser.
        detail: String,
    },

    /// A configuration file parsed, but says something that cannot be honored.
    Setting {
        /// The setting at fault, in the form it is written in the file.
        key: String,

        /// What is wrong with it, and what would be right.
        detail: String,
    },

    /// No dictionary could be found for the configured language.
    DictionaryNotFound {
        /// The language that was asked for.
        language: String,

        /// Every directory that was looked in, in the order they were tried.
        searched: Vec<Utf8PathBuf>,
    },

    /// A dictionary or word list was found but could not be used.
    Engine(cargo_spellotron_engine::WordError),
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Io {
                operation,
                ref path,
                ref source,
            } => write!(f, "cannot {operation} {}: {source}", sanitize::present(path.as_str(), false)),
            Self::Config { ref path, ref detail } => write!(
                f,
                "cannot use {}: {}",
                sanitize::present(path.as_str(), false),
                sanitize::present(detail, false)
            ),
            Self::Setting { ref key, ref detail } => write!(
                f,
                "the setting `{}` cannot be used: {}",
                sanitize::present(key, false),
                sanitize::present(detail, false)
            ),
            Self::DictionaryNotFound {
                ref language,
                ref searched,
            } => {
                writeln!(
                    f,
                    "no dictionary for `{}` was found. Looked in:",
                    sanitize::present(language, false)
                )?;

                for path in searched {
                    writeln!(f, "    {}", sanitize::present(path.as_str(), false))?;
                }

                write!(
                    f,
                    "Install a Hunspell dictionary into one of those directories, or name another \
                     with `dictionary.search-paths` or `--search-path`."
                )
            }
            Self::Engine(ref error) => Display::fmt(error, f),
        }
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match *self {
            Self::Io { ref source, .. } => Some(source),
            Self::Engine(ref error) => Some(error),
            Self::Config { .. } | Self::Setting { .. } | Self::DictionaryNotFound { .. } => None,
        }
    }
}

impl From<cargo_spellotron_engine::WordError> for Error {
    fn from(error: cargo_spellotron_engine::WordError) -> Self {
        Self::Engine(error)
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, IoOperation};
    use camino::Utf8PathBuf;
    use core::error::Error as _;
    use std::io;

    #[test]
    fn an_io_error_names_the_file_and_the_cause() {
        let error = Error::Io {
            operation: IoOperation::Read,
            path: Utf8PathBuf::from("src/main.rs"),
            source: io::Error::new(io::ErrorKind::NotFound, "no such file"),
        };

        assert_eq!(error.to_string(), "cannot read src/main.rs: no such file");
        assert!(error.source().is_some());
    }

    #[test]
    fn io_errors_name_write_replace_and_output_operations() {
        for (operation, path, expected) in [
            (IoOperation::Write, "spellotron.toml", "cannot write spellotron.toml"),
            (
                IoOperation::Replace,
                "spellotron-baseline.txt",
                "cannot replace spellotron-baseline.txt",
            ),
            (IoOperation::Output, "<output>", "cannot write to <output>"),
        ] {
            let error = Error::Io {
                operation,
                path: Utf8PathBuf::from(path),
                source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
            };

            assert!(error.to_string().starts_with(expected), "{error}");
            assert!(error.to_string().ends_with("denied"), "{error}");
        }
    }

    #[test]
    fn a_configuration_error_names_the_file() {
        let error = Error::Config {
            path: Utf8PathBuf::from("spellotron.toml"),
            detail: String::from("unknown field `wibble` at line 4"),
        };

        assert_eq!(error.to_string(), "cannot use spellotron.toml: unknown field `wibble` at line 4");
    }

    #[test]
    fn a_setting_error_names_the_setting_as_it_is_written() {
        let error = Error::Setting {
            key: String::from("options.scope"),
            detail: String::from("`commnet` is not a segment kind; expected one of comment, doc-comment, string, prose"),
        };

        assert!(error.to_string().starts_with("the setting `options.scope` cannot be used:"));
    }

    #[test]
    fn a_missing_dictionary_lists_every_directory_that_was_tried() {
        let error = Error::DictionaryNotFound {
            language: String::from("en_US"),
            searched: vec![Utf8PathBuf::from("/a"), Utf8PathBuf::from("/b")],
        };

        let message = error.to_string();

        assert!(message.contains("/a"), "{message}");
        assert!(message.contains("/b"), "{message}");
        assert!(message.contains("--search-path"), "the message must say what to do: {message}");
    }

    #[test]
    fn an_error_that_explains_itself_offers_no_cause_to_chase() {
        // A cause is only worth reporting when it says something the message does not; these
        // three carry their whole explanation already.
        let errors = [
            Error::Config {
                path: Utf8PathBuf::from("spellotron.toml"),
                detail: String::from("unknown field `wibble` at line 4"),
            },
            Error::Setting {
                key: String::from("options.scope"),
                detail: String::from("`commnet` is not a segment kind"),
            },
            Error::DictionaryNotFound {
                language: String::from("en_US"),
                searched: vec![Utf8PathBuf::from("/a")],
            },
        ];

        for error in &errors {
            assert!(error.source().is_none(), "{error}");
        }
    }

    #[test]
    fn an_engine_error_is_reported_as_the_engine_phrased_it() {
        let inner =
            cargo_spellotron_engine::Dictionary::new("SET UTF-8\n", "bad count\n").expect_err("the malformed dictionary is rejected");
        let error = Error::from(inner);

        assert!(error.to_string().starts_with("cannot read dictionary:"));
        assert!(error.source().is_some());
    }
}
