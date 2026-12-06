//! Shared vertical scrollbar geometry. Wheel delta is positive towards the bottom.
use crate::canvas::GuiCanvas;

pub fn wheel(start: usize, delta: i8, total: usize, rows: usize) -> usize {
    start
        .saturating_add_signed(delta as isize * 3)
        .min(total.saturating_sub(rows))
}

pub fn draw(
    canvas: &mut GuiCanvas,
    x: usize,
    y: usize,
    h: usize,
    start: usize,
    total: usize,
    rows: usize,
) {
    canvas.fill_rect(x, y, 12, h, (0xD9, 0xE2, 0xEC));
    let thumb = if total <= rows {
        h
    } else {
        (rows * h / total).max(16).min(h)
    };
    let offset =
        start.min(total.saturating_sub(rows)) * (h - thumb) / total.saturating_sub(rows).max(1);
    canvas.fill_rect(x + 2, y + offset, 8, thumb, (0x94, 0xA3, 0xB8));
}

pub fn position(my: usize, y: usize, h: usize, total: usize, rows: usize) -> usize {
    let thumb = if total <= rows {
        h
    } else {
        (rows * h / total).max(16).min(h)
    };
    let travel = h.saturating_sub(thumb);
    my.saturating_sub(y + thumb / 2).min(travel) * total.saturating_sub(rows) / travel.max(1)
}
