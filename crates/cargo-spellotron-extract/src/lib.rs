#![forbid(
    unsafe_code,
    reason = "this crate reads borrowed text and reports byte ranges into it; there is nothing here that a raw pointer would make faster than the compiler already does"
)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![allow(
    clippy::redundant_pub_crate,
    reason = "this crate's modules are private, so the lint fires on every pub(crate) item in them; taking its advice and widening them to `pub` is exactly what the private module tree exists to prevent"
)]

//! Finds the checkable text in a source file, in any of two dozen languages.
//!
//! A spell checker for code spends most of its accuracy budget before the dictionary is ever
//! consulted, on one question: *which parts of this file are prose?* Check everything and the
//! output is unusable. Check nothing but Markdown and the typos that matter — the ones in the
//! documentation comment that becomes the published API documentation — go unfound.
//!
//! ```
//! use cargo_spellotron_extract::{Language, SegmentKind, extract};
//!
//! let source = "/// Reads the file.\nfn read() { let greeting = \"hello\"; }\n";
//!
//! let segments = extract(Language::Rust, source);
//!
//! assert_eq!(segments[0].kind(), SegmentKind::DocComment);
//! assert_eq!(segments[0].text(source), Some("Reads the file."));
//! assert_eq!(segments[1].kind(), SegmentKind::Identifier);
//! assert_eq!(segments[1].text(source), Some("read"));
//! assert_eq!(segments[3].kind(), SegmentKind::StringLiteral);
//! assert_eq!(segments[3].text(source), Some("hello"));
//! ```
//!
//! # Why not tree-sitter?
//!
//! Because tree-sitter's grammars are generated C, compiled by a C compiler at build time. This
//! crate promises a pure-Rust build on every target, including WebAssembly, and locating comments
//! requires lexical scanning rather than a full parse tree. A scanner driven by a per-language
//! table provides the needed precision without a C toolchain.
//!
//! The cost is honest and worth naming: this crate knows where comments, literals and declared
//! names *are*, and nothing about what they *mean*. It cannot tell a test fixture's string from a
//! user-facing one, and it recognizes a declaration by the keyword that introduces it rather than
//! by parsing one. Both are the caller's business, and both are reachable later without changing
//! the shape of what is here.

mod extraction;
mod language;
mod scanner;
mod segment;
mod suppressions;
mod syntax;

pub use extraction::{extract, extract_into};
pub use language::Language;
pub use segment::{Segment, SegmentKind};
pub use suppressions::Suppressions;
