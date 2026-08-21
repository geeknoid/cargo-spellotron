use core::fmt::{self, Display, Formatter};
use core::ops::Range;

/// A byte range within a file.
///
/// Byte offsets rather than line and column, because that is what every stage of the pipeline can
/// carry losslessly and cheaply: extraction produces them, the tokenizer refines them without
/// re-scanning, and a fix applies by splicing the original bytes. Line and column are a rendering
/// concern and are computed once, at the edge, where the file's line map is at hand.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_text::Span;
///
/// let span = Span::new(6, 11);
///
/// assert_eq!((span.start, span.end), (6, 11));
/// assert_eq!(span.len(), 5);
/// assert!(span.contains(8));
/// assert_eq!(span.slice("hello world"), Some("world"));
/// assert_eq!(span.shifted(10).to_string(), "16..21");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Span {
    /// Byte offset of the first byte, from the start of the file.
    pub start: usize,

    /// Byte offset one past the last byte.
    pub end: usize,
}

impl Span {
    /// Creates a span covering `start..end`.
    ///
    /// See [`Span`] for a complete range example.
    #[must_use]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// The number of bytes covered.
    ///
    /// See [`Span`] for a complete range example.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// Whether the span covers no bytes at all.
    ///
    /// See [`Span`] for a complete range example.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    /// Returns this span shifted forward by `offset` bytes.
    ///
    /// This is how a span measured within an extracted fragment becomes a span within the file the
    /// fragment came from. Saturating rather than wrapping: a span past the end of the address
    /// space is nonsense either way, and a panic in a spell checker is worse than a clamped number.
    ///
    /// See [`Span`] for a shifting example.
    #[must_use]
    pub const fn shifted(&self, offset: usize) -> Self {
        Self {
            start: self.start.saturating_add(offset),
            end: self.end.saturating_add(offset),
        }
    }

    /// Whether `offset` falls within the span.
    ///
    /// See [`Span`] for a containment example.
    #[must_use]
    pub const fn contains(&self, offset: usize) -> bool {
        offset >= self.start && offset < self.end
    }

    /// Returns the covered text when this span is valid.
    ///
    /// Returns `None` when the range is out of bounds or does not lie on character boundaries.
    /// Spans arrive from extractors, editors, and configuration, so a bad one should cost a
    /// skipped diagnostic rather than the process.
    ///
    /// See [`Span`] for a slicing example.
    #[must_use]
    pub fn slice<'a>(&self, text: &'a str) -> Option<&'a str> {
        text.get(Range::from(*self))
    }
}

impl From<Span> for Range<usize> {
    fn from(span: Span) -> Self {
        span.start..span.end
    }
}

impl From<Range<usize>> for Span {
    fn from(range: Range<usize>) -> Self {
        Self::new(range.start, range.end)
    }
}

impl Display for Span {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}..{}", self.start, self.end)
    }
}
