use crate::{sql::Statement, sql_analysis::SqlTextSpan};
use lsp_types::{Position, Range, TextDocumentContentChangeEvent};

pub(crate) struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    pub fn new(text: &'a str) -> Self {
        Self { text, starts: std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect() }
    }

    pub fn position(&self, offset: usize) -> Position {
        let line = self.starts.partition_point(|&i| i <= offset) - 1;
        let col = self.text[self.starts[line]..offset].trim_end_matches('\r').encode_utf16().count();
        Position::new(line as u32, col as u32)
    }

    pub(crate) fn offset(&self, p: Position) -> Option<usize> {
        let start = *self.starts.get(p.line as usize)?;
        let line = self.text[start..].split(['\n', '\r']).next()?;
        let mut col = 0;
        for (i, c) in line.char_indices() {
            if col == p.character {
                return Some(start + i);
            }
            col += c.len_utf16() as u32;
            if col > p.character {
                return None;
            }
        }
        (col == p.character).then_some(start + line.len())
    }

    // DBX columns are one-based Unicode scalars with inclusive ends. LSP is zero-based UTF-16, end-exclusive.
    pub fn range(&self, stmt: &Statement<'_>, span: SqlTextSpan) -> Range {
        let first = self.starts.partition_point(|&i| i <= stmt.start) - 1;
        let at = |line: usize, column: usize| {
            let start = if line <= 1 { stmt.start } else { *self.starts.get(first + line - 1).unwrap_or(&stmt.end) };
            if start >= stmt.end {
                return stmt.end;
            }
            let row = self.text[start..stmt.end].split(['\n', '\r']).next().unwrap_or("");
            start + row.char_indices().nth(column).map_or(row.len(), |(i, _)| i)
        };
        let mut start = at(span.start_line, span.start_column.saturating_sub(1));
        let mut end = at(span.end_line, span.end_column).max(start);
        // Give EOF errors a visible underline even in clients that hide empty ranges.
        if start == end {
            if self.text[end..].starts_with(';') {
                end += 1;
            } else if let Some((i, c)) = self.text[stmt.start..end].trim_end().char_indices().next_back() {
                start = stmt.start + i;
                end = start + c.len_utf8();
            }
        }
        Range::new(self.position(start), self.position(end))
    }
}

/// The ranges in a change batch refer to the result of the preceding edit.
pub fn apply_changes(text: &str, changes: Vec<TextDocumentContentChangeEvent>) -> Option<String> {
    let mut result = text.to_owned();
    for change in changes {
        if let Some(range) = change.range {
            let lines = Lines::new(&result);
            let (from, to) = (lines.offset(range.start)?, lines.offset(range.end)?);
            if from > to {
                return None;
            }
            result.replace_range(from..to, &change.text);
        } else {
            result = change.text;
        }
    }
    Some(result)
}
