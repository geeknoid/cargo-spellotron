//! A Language Server Protocol server that reports misspellings as you type.
//!
//! Spell checking in an editor and spell checking in CI are the same job seen from two angles, and
//! a project that does them with two different tools ends up with two different answers. This
//! crate is the editor angle: it wraps whatever checker the caller supplies, keeps track of the
//! documents the editor has open, and turns findings into diagnostics and quick fixes.
//!
//! # What this crate does not decide
//!
//! It has no opinion about dictionaries, configuration files, or which parts of a file are prose.
//! All of that arrives through the [`Analyzer`] trait, supplied by the caller. That is what keeps
//! this crate free of a dependency on the command line tool — the two share a checker, not a
//! process — and what lets the server be tested against an analyzer that returns exactly what a
//! test needs.
//!
//! # No native dependencies
//!
//! Like the rest of this project, nothing here compiles C. An editor extension that cannot be
//! installed because the user has no native toolchain is the problem this project exists to
//! remove, and the constraint is enforced in CI rather than remembered.
//!
//! # Example
//!
//! ```no_run
//! use camino::Utf8Path;
//! use cargo_spellotron_lsp::{Analyzer, Issue, Server};
//!
//! struct Never;
//!
//! impl Analyzer for Never {
//!     fn analyze(&mut self, _path: &Utf8Path, _source: &str, _out: &mut Vec<Issue>) {}
//! }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! let (connection, io) = lsp_server::Connection::stdio();
//! let mut server = Server::new(Never);
//! let _params = server.initialize(&connection)?;
//!
//! // The result is held rather than returned here, because the connection has to be dropped
//! // first. The I/O writer thread runs until every sender to it is gone, and `connection` owns
//! // one; join it while `connection` is still in scope and the join waits forever for a sender
//! // that will never be dropped. So: keep the outcome, drop the connection, then join, then let
//! // the outcome decide what this function returns.
//! let served = server.serve(&connection);
//! drop(connection);
//! served?;
//! io.join()?;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code, reason = "a language server has no business dereferencing raw pointers")]
#![allow(
    clippy::redundant_pub_crate,
    reason = "items in private modules are marked pub(crate) to state what the crate relies on"
)]

mod analyzer;
mod documents;
mod error;
mod loader;
mod server;
mod text_index;

pub use analyzer::{Analyzer, ConfigExclusion, HoverExplanation, Insertion, Issue, IssueKind, IssueSeverity, RememberError};
pub use documents::{Documents, IntoIter as DocumentsIntoIter, Iter as DocumentsIter, IterMut as DocumentsIterMut};
pub use error::{InitializeError, ServeError};
pub use loader::{DocumentLoadError, DocumentLoader, NativeDocumentLoader};
pub use server::{IGNORE_SESSION_COMMAND, REMEMBER_COMMAND, REMEMBER_EVERYWHERE_COMMAND, SOURCE, Server, path_of};
pub use text_index::TextIndex;
