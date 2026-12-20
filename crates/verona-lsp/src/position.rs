//! Protocol positions, display coordinates and code-action ranges (#1021).

use lsp_types::{Position, Range};

/// Advance across a complete slice of source. The caller splits at symbol
/// boundaries, so a CRLF always stays in one slice.
pub(crate) fn advance(mut position: Position, text: &str) -> Option<Position> {
    let mut after_cr = false;
    for ch in text.chars() {
        match ch {
            '\n' if after_cr => {}
            '\r' | '\n' => {
                position.line = position.line.checked_add(1)?;
                position.character = 0;
            }
            _ => {
                let units = u32::try_from(ch.len_utf16()).ok()?;
                position.character = position.character.checked_add(units)?;
            }
        }
        after_cr = ch == '\r';
    }
    Some(position)
}

pub(crate) fn document_end(text: &str) -> Option<Position> {
    advance(Position::default(), text)
}

/// One-based line and UTF-16 column. Widen before adding one.
pub(crate) fn display(position: Position) -> (u64, u64) {
    (
        u64::from(position.line) + 1,
        u64::from(position.character) + 1,
    )
}

/// Nonempty half-open ranges must share text. A point diagnostic belongs
/// to the selection if the point lies inside it, including its start.
pub(crate) fn diagnostic_intersects(selection: Range, diagnostic: Range) -> bool {
    if diagnostic.start == diagnostic.end {
        return (selection.start..selection.end).contains(&diagnostic.start);
    }
    selection.start.max(diagnostic.start) < selection.end.min(diagnostic.end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_wire_positions_and_widened_display_cover_the_limit() {
        let last = Position::new(u32::MAX, u32::MAX);
        assert_eq!(display(last), (1 << 32, 1 << 32));
        assert_eq!(advance(last, "x"), None);
        assert_eq!(advance(last, "\r\n"), None);
        assert_eq!(advance(Position::new(0, u32::MAX - 1), "🚩"), None);
        assert_eq!(
            advance(Position::new(0, u32::MAX), "\r\n"),
            Some(Position::new(1, 0))
        );
    }

    fn span(start: u32, end: u32) -> Range {
        Range::new(Position::new(0, start), Position::new(0, end))
    }

    #[test]
    fn nonempty_ranges_must_share_text() {
        let selection = span(3, 7);
        assert!(!diagnostic_intersects(span(4, 4), selection));
        for (start, end) in [(0, 3), (7, 10), (9, 10)] {
            assert!(!diagnostic_intersects(selection, span(start, end)));
        }
        for (start, end) in [(2, 4), (3, 7), (4, 6), (6, 8), (0, 10)] {
            assert!(diagnostic_intersects(selection, span(start, end)));
        }
    }

    #[test]
    fn point_diagnostics_include_the_start_and_exclude_the_end() {
        let selection = span(3, 7);
        for point in [2, 3, 5, 7, 8] {
            assert_eq!(
                diagnostic_intersects(selection, span(point, point)),
                matches!(point, 3 | 5)
            );
        }
    }
}
