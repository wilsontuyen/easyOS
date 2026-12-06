//! UTF-8 buffers contain no encoding signature. Never cut a Unicode scalar in half.
pub fn prefix_len(text: &str, limit: usize) -> usize {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}
pub fn copy(text: &str, output: &mut [u8]) -> usize {
    let n = prefix_len(text, output.len());
    output[..n].copy_from_slice(&text.as_bytes()[..n]);
    n
}
pub fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

#[path = "vietnamese_font_data.rs"]
mod data;
pub const FONT_WIDTH: usize = data::WIDTH;
pub const FONT_HEIGHT: usize = data::HEIGHT;
pub const FONT_BASELINE: usize = data::BASELINE;

/// One screen cell per base letter, including Vietnamese decomposed accent sequences.
pub struct Cells<'a> {
    remaining: &'a str,
}
pub fn cells(text: &str) -> Cells<'_> {
    Cells {
        remaining: without_bom(text),
    }
}
pub fn cell_indices(text: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut iter = cells(text);
    let mut offset = text.len() - iter.remaining.len();
    core::iter::from_fn(move || {
        let start = offset;
        let c = iter.next()?;
        offset = text.len() - iter.remaining.len();
        Some((start, c))
    })
}
impl Iterator for Cells<'_> {
    type Item = char;
    fn next(&mut self) -> Option<char> {
        let mut base = self.remaining.chars().next()?;
        self.remaining = &self.remaining[base.len_utf8()..];
        while let Some(mark) = self.remaining.chars().next() {
            if !matches!(mark, '\u{300}'..='\u{36f}') {
                break;
            }
            let Some(&(_, _, composed)) = data::COMPOSE
                .iter()
                .find(|&&(a, b, _)| a == base && b == mark)
            else {
                break;
            };
            self.remaining = &self.remaining[mark.len_utf8()..];
            base = composed;
        }
        Some(base)
    }
}
pub fn font_glyph(c: char) -> Option<&'static [u8; 112]> {
    data::GLYPHS
        .binary_search_by_key(&c, |&(ch, _)| ch)
        .ok()
        .map(|i| &data::GLYPHS[i].1)
}
pub fn glyph_or_fallback(c: char) -> &'static [u8; 112] {
    font_glyph(c).unwrap_or_else(|| font_glyph('?').expect("UI font must contain '?'"))
}
pub fn previous(bytes: &[u8], index: usize) -> usize {
    let text = core::str::from_utf8(bytes).unwrap_or("");
    cell_indices(text)
        .take_while(|&(i, _)| i < index)
        .last()
        .map_or(0, |(i, _)| i)
}
pub fn next(bytes: &[u8], index: usize) -> usize {
    let text = core::str::from_utf8(bytes).unwrap_or("");
    cell_indices(text)
        .find(|&(i, _)| i > index)
        .map_or(text.len(), |(i, _)| i)
}
/// Byte boundary after at most `count` displayed letters (not UTF-8 bytes).
pub fn cell_end(text: &str, count: usize) -> usize {
    let mut iter = cells(text);
    for _ in 0..count {
        if iter.next().is_none() {
            break;
        }
    }
    text.len() - iter.remaining.len()
}
