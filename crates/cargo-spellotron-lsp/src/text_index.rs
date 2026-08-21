use lsp_types::Position;

/// A document's line boundaries, for converting between byte offsets and protocol positions.
///
/// The protocol counts columns in UTF-16 code units, and this tool counts in bytes. The conversion
/// is the single most common source of off-by-one bugs in a language server, and the only way for
/// it not to be one here is for it to live in one place with tests of its own.
///
/// # Example
///
/// ```
/// use lsp_types::Position;
/// use cargo_spellotron_lsp::TextIndex;
///
/// let text = "// 😀 word\n";
/// let index = TextIndex::new(text);
/// let word = text.find("word").expect("the word is present");
///
/// assert_eq!(index.position(word), Position { line: 0, character: 6 });
/// assert_eq!(index.offset(Position { line: 0, character: 6 }), word);
/// ```
#[derive(Debug)]
pub struct TextIndex<'a> {
    text: &'a str,

    /// The byte offset at which each line starts. Always begins with zero.
    starts: Vec<usize>,
}

impl<'a> TextIndex<'a> {
    /// Indexes `text`.
    ///
    /// See the [`TextIndex` example](TextIndex#example).
    #[must_use]
    pub fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        let bytes = text.as_bytes();
        let mut offset = 0;

        while offset < bytes.len() {
            match bytes[offset] {
                b'\r' if bytes.get(offset + 1) == Some(&b'\n') => {
                    starts.push(offset + 2);
                    offset += 1;
                }
                b'\r' | b'\n' => starts.push(offset + 1),
                _ => {}
            }

            offset += 1;
        }

        Self { text, starts }
    }

    /// The protocol position of a byte offset.
    ///
    /// See the [`TextIndex` example](TextIndex#example).
    #[must_use]
    pub fn position(&self, offset: usize) -> Position {
        let offset = offset.min(self.text.len());
        let index = self.starts.partition_point(|start| *start <= offset).saturating_sub(1);
        let start = self.starts.get(index).copied().unwrap_or(0);

        let character = self
            .text
            .get(start..offset)
            .map_or(0, |prefix| prefix.chars().map(char::len_utf16).sum::<usize>());

        Position {
            line: u32::try_from(index).unwrap_or(u32::MAX),
            character: u32::try_from(character).unwrap_or(u32::MAX),
        }
    }

    /// The byte offset of a protocol position.
    ///
    /// A position past the end of a line, or past the end of the document, is clamped rather than
    /// refused. Editors do send such positions — a selection that ends at the end of a line is the
    /// usual case — and a server that treats them as errors is a server that stops responding.
    ///
    /// See the [`TextIndex` example](TextIndex#example).
    #[must_use]
    pub fn offset(&self, position: Position) -> usize {
        let line = position.line as usize;
        let Some(start) = self.starts.get(line).copied() else {
            return self.text.len();
        };

        // Both ends come from `starts`, which holds ascending character boundaries within the same
        // text, so the slice is always there; were it not, an empty line clamps to `end`, which is
        // the same sort of answer this function gives for a position past the end of the document.
        let end = self.starts.get(line + 1).map_or(self.text.len(), |next| {
            let bytes = self.text.as_bytes();
            let before_break = next.saturating_sub(1);

            if bytes.get(before_break) == Some(&b'\n') && bytes.get(before_break.saturating_sub(1)) == Some(&b'\r') {
                before_break.saturating_sub(1)
            } else {
                debug_assert!(matches!(bytes.get(before_break), Some(b'\r' | b'\n')));
                before_break
            }
        });
        let text = self.text.get(start..end).unwrap_or_default();

        let mut remaining = position.character as usize;

        for (offset, character) in text.char_indices() {
            if remaining == 0 {
                return start + offset;
            }

            remaining = remaining.saturating_sub(character.len_utf16());
        }

        end
    }
}
