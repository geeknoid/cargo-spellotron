use core::ops::Range;

/// Where a byte offset falls in a file, using unified-diff line boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    /// The line, counted from one.
    pub line: usize,

    /// The column, counted from one in characters rather than bytes.
    pub column: usize,
}

/// The line boundaries of a file, so that offsets can be turned into positions.
///
/// Built once per file rather than per finding: locating an offset by scanning from the start of
/// the file is fine for one misspelling and quadratic for a thousand, and a file with a thousand
/// misspellings is exactly the case someone is running the tool to fix.
#[derive(Debug)]
pub struct LineIndex<'a> {
    source: &'a str,

    /// The byte offset at which each line starts. Always begins with zero.
    starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    /// Indexes the lines of `source`, with line feed as the sole line boundary.
    ///
    /// This is Git's unified-diff model: CRLF ends a line at its LF, while a bare carriage return
    /// is content. Reports and diff filtering therefore use the same coordinates.
    #[must_use]
    pub fn new(source: &'a str) -> Self {
        let mut starts = vec![0];
        let bytes = source.as_bytes();
        for (offset, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                starts.push(offset + 1);
            }
        }

        Self { source, starts }
    }

    /// The number of lines, counting a trailing newline as ending a line rather than starting one.
    #[must_use]
    pub fn line_count(&self) -> usize {
        if self.source.ends_with('\n') {
            self.starts.len() - 1
        } else {
            self.starts.len()
        }
    }

    /// Where `offset` falls.
    ///
    /// An offset past the end of the file is reported at the end of the file rather than refused,
    /// because a caller in that position has nothing better to do with the failure and a position
    /// that is merely approximate is more useful than none.
    #[must_use]
    pub fn locate(&self, offset: usize) -> Location {
        let offset = offset.min(self.source.len());
        let index = self.starts.partition_point(|start| *start <= offset).saturating_sub(1);
        let start = self.starts.get(index).copied().unwrap_or(0);

        let column = self.source.get(start..offset).map_or(1, |text| text.chars().count() + 1);

        Location { line: index + 1, column }
    }

    /// The text of `line`, counted from one, without its line ending.
    #[must_use]
    pub fn line_text(&self, line: usize) -> Option<&'a str> {
        let start = *self.starts.get(line.checked_sub(1)?)?;
        let end = self.starts.get(line).map_or(self.source.len(), |next| *next);

        let text = self.source.get(start..end)?;
        Some(text.strip_suffix('\n').map_or(text, |line| line.strip_suffix('\r').unwrap_or(line)))
    }

    /// The byte range of `line` within the file, without its line ending.
    #[must_use]
    pub fn line_range(&self, line: usize) -> Option<Range<usize>> {
        let start = *self.starts.get(line.checked_sub(1)?)?;
        let text = self.line_text(line)?;

        Some(start..start + text.len())
    }
}
