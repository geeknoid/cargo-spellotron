//! A word- and document-level Rust API for checking source code and prose.
//!
//! The crate contains both the word-level spelling engine and the document layer that selects
//! prose-bearing source segments. It returns diagnostics whose spans point into the original
//! document.
//!
//! ```
//! use cargo_spellotron_engine::{Checker, Dictionary, Document, Language, SegmentKind};
//!
//! # fn main() -> Result<(), cargo_spellotron_engine::Error> {
//! let dictionary = Dictionary::new("SET UTF-8\n", "3\nhello\nreads\nworld\n")?;
//! let checker = Checker::builder(dictionary)
//!     .segments([SegmentKind::DocComment])
//!     .build();
//! let source = "/// hello wrold\nfn reads() {}";
//!
//! let diagnostics = checker.check(Document::new(Language::Rust, source));
//!
//! assert_eq!(diagnostics.len(), 1);
//! assert_eq!(diagnostics[0].word(), "wrold");
//! assert_eq!(diagnostics[0].span().slice(source), Some("wrold"));
//! # Ok(())
//! # }
//! ```

#![forbid(
    unsafe_code,
    reason = "the public API composes safe text-processing crates and needs no raw memory access"
)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

extern crate alloc;

mod builder;
mod casefold;
mod checker;
mod corpus;
mod diagnostic;
mod dictionary;
mod document;
mod error;
mod misspelling;
mod options;
mod policy;
mod tokenizer;
mod verdict;
mod word;
mod word_checker;
mod word_error;
mod wordlist;

pub use builder::CheckerBuilder;
pub use checker::{CheckScratch, Checker, check_with_word_checker, check_with_word_checker_into, check_with_word_checker_segments_into};
pub use diagnostic::Diagnostic;
pub use document::Document;
pub use error::Error;
pub use options::CheckOptions;

#[doc(inline)]
pub use cargo_spellotron_extract::{Language, Segment, SegmentKind, Suppressions, extract_into};
#[doc(inline)]
pub use cargo_spellotron_text::{Span, edits};
pub use corpus::{Corpus, CorpusIter};
pub use dictionary::{Dictionary, Inheritance};
pub use misspelling::{Misspelling, SpellingReason};
pub use policy::{Policy, PolicyBuilder};
pub use tokenizer::Tokenizer;
pub use verdict::Verdict;
pub use word::Word;
pub use word_checker::WordChecker;
pub use word_error::WordError;
pub use wordlist::{WordList, WordListIter};
