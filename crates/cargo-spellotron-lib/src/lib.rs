//! The implementation of the `spellotron` command.
//!
//! This crate exists so that the tool's behavior can be tested without spawning a process, and so
//! that the binary crate stays small enough to read in one sitting. It is published only because
//! the binary depends on it; nothing here is a stable interface, and it will change without
//! notice.
//!
//! If you want to check spelling from your own program, use `cargo-spellotron-engine`. Use
//! `cargo-spellotron-engine::WordChecker` or `cargo-spellotron-extract` directly only for lower-level word
//! checking and extraction work. Those are the supported libraries; this is application plumbing.

#![doc(hidden)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![forbid(unsafe_code, reason = "a spell checker has no business dereferencing raw pointers")]
#![allow(
    clippy::redundant_pub_crate,
    reason = "items in private modules are marked pub(crate) to state what the crate relies on"
)]

pub mod baseline;
pub mod builtin;
pub(crate) mod catalog;
pub mod commands;
pub(crate) mod commit;
pub mod config;
pub(crate) mod corrections;
pub(crate) mod dictionary;
pub(crate) mod diff;
pub(crate) mod discover;
pub mod engine;
pub(crate) mod findings_cache;
pub(crate) mod fix;
pub mod host;
pub(crate) mod install;
pub(crate) mod links;
pub(crate) mod path;
pub mod patterns;
pub(crate) mod persist;
pub mod profile;
pub(crate) mod project_root;
pub mod report;
pub(crate) mod run;
pub(crate) mod sanitize;
pub mod variants;
pub(crate) mod views;
pub mod vocabulary;
pub(crate) mod vocabulary_catalog;
pub(crate) mod vocabulary_install;
pub(crate) mod word_list;
pub(crate) mod workspace;

mod error;

pub use error::{Error, IoOperation};
