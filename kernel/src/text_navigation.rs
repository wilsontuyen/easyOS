//! Cursor positions in the same wrapped rows that Notepad draws.

pub fn position(text: &[u8], columns: usize, index: usize) -> (usize, usize) {
    let columns = columns.max(1);
    let (mut row, mut column) = (0, 0);
    let text = core::str::from_utf8(text).unwrap_or("");
    for (_, ch) in crate::text::cell_indices(text).take_while(|&(i, _)| i < index) {
        if ch == '\n' || column + 1 == columns {
            row += 1;
            column = 0;
        } else {
            column += 1;
        }
    }
    (row, column)
}

/// Find the nearest cursor position on a row, clamping at short/empty lines.
pub fn index_at(text: &[u8], columns: usize, target_row: usize, target_column: usize) -> usize {
    let columns = columns.max(1);
    let (mut row, mut column) = (0, 0);
    let mut closest = 0;
    let mut found_row = false;
    let text = core::str::from_utf8(text).unwrap_or("");
    for (index, ch) in crate::text::cell_indices(text).chain(core::iter::once((text.len(), '\0'))) {
        if row > target_row || (row == target_row && column > target_column) {
            return closest;
        }
        if row == target_row {
            found_row = true;
            closest = index;
        }
        if index < text.len() {
            if ch == '\n' || column + 1 == columns {
                row += 1;
                column = 0;
            } else {
                column += 1;
            }
        }
    }
    if found_row {
        closest
    } else {
        text.len()
    }
}

pub fn line_start(text: &[u8], index: usize) -> usize {
    text[..index.min(text.len())]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1)
}

pub fn line_end(text: &[u8], index: usize) -> usize {
    let index = index.min(text.len());
    text[index..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(text.len(), |i| index + i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_trailing_lines() {
        assert_eq!(position(b"", 78, 0), (0, 0));
        assert_eq!(index_at(b"", 78, 100, 100), 0);
        assert_eq!(position(b"a\n\n", 78, 3), (2, 0));
        assert_eq!(index_at(b"a\n\n", 78, 1, 20), 2);
        assert_eq!(index_at(b"a\n\n", 78, 2, 20), 3);
    }

    #[test]
    fn wrapped_cursor_positions_round_trip() {
        let text = b"abcdef\n\nxy\n1234567";
        for columns in [1, 2, 3, 78] {
            for index in 0..=text.len() {
                let (row, column) = position(text, columns, index);
                assert_eq!(index_at(text, columns, row, column), index);
            }
        }
    }

    #[test]
    fn short_lines_clamp_but_preferred_column_can_be_restored() {
        let text = b"abcd\nx\n\nabcdef";
        assert_eq!(index_at(text, 78, 1, 4), 6);
        assert_eq!(index_at(text, 78, 2, 4), 7);
        assert_eq!(index_at(text, 78, 3, 4), 12);
        assert_eq!(index_at(text, 78, 100, 4), text.len());
    }

    #[test]
    fn home_and_end_use_logical_lines() {
        let text = b"abcd\n\nxy\n";
        assert_eq!((line_start(text, 2), line_end(text, 2)), (0, 4));
        assert_eq!((line_start(text, 5), line_end(text, 5)), (5, 5));
        assert_eq!((line_start(text, 7), line_end(text, 7)), (6, 8));
        assert_eq!(
            (line_start(text, text.len()), line_end(text, text.len())),
            (9, 9)
        );
    }

    #[test]
    fn full_buffer_and_page_boundaries() {
        let text = [b'a'; 512];
        assert_eq!(position(&text, 78, 512), (6, 44));
        assert_eq!(index_at(&text, 78, 3, 44), 278);
        assert_eq!(index_at(&text, 78, 19, 44), 512);
        assert_eq!(position(&text, 0, 512), (512, 0));
    }
}
