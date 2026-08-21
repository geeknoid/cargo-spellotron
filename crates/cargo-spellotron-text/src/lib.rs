#![forbid(unsafe_code, reason = "source ranges and bounded text distance need no raw memory access")]

//! Domain-neutral text primitives shared by the Spellotron libraries.
//!
//! [`Span`] carries byte ranges between extraction, checking, diagnostics, and protocol adapters.
//! [`edits`] computes the bounded transposition-aware distance used by near-miss checks.
//!
//! ```
//! use cargo_spellotron_text::{Span, edits};
//!
//! let span = Span::new(6, 11);
//! assert_eq!(span.slice("hello world"), Some("world"));
//! assert_eq!(edits("alpah", "alpha", 1), Some(1));
//! ```

mod distance;
mod span;

pub use distance::edits;
pub use span::Span;
