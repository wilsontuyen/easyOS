//! Shared vertical scrollbar with up/down arrow triangles, hover auto-scroll,
//! click step-scroll, and track thumb dragging. Wheel delta is positive downwards.
use crate::canvas::GuiCanvas;

pub const WIDTH: usize = 13;
pub const BTN_H: usize = 14;
/// Initial hover delay (80 ms at 100 Hz) before auto-scroll starts, preventing
/// accidental scrolling when sweeping the pointer rapidly across the scrollbar.
const INITIAL_DELAY_TICKS: u64 = 8;
/// Repeat interval (120 ms at 100 Hz) between wheel-equivalent auto-scroll steps.
const REPEAT_TICKS: u64 = 12;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ArrowHover {
    #[default]
    None,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ScrollState {
    pub dragging: bool,
    pub hover: ArrowHover,
    next_tick: u64,
}

impl ScrollState {
    pub const fn new() -> Self {
        Self {
            dragging: false,
            hover: ArrowHover::None,
            next_tick: 0,
        }
    }

    pub fn active(&self) -> bool {
        self.dragging || self.hover != ArrowHover::None
    }

    pub fn clear_hover(&mut self) -> bool {
        if self.hover != ArrowHover::None {
            self.hover = ArrowHover::None;
            true
        } else {
            false
        }
    }

    pub fn on_up(&mut self) {
        self.dragging = false;
    }

    /// Updates hover or thumb drag on pointer move.
    /// Returns `(Some(new_start_if_scrolled), hover_visual_changed)`.
    pub fn on_move(
        &mut self,
        mx: usize,
        my: usize,
        x: usize,
        y: usize,
        h: usize,
        start: usize,
        total: usize,
        rows: usize,
    ) -> (Option<usize>, bool) {
        if self.dragging {
            let next = position(my, y, h, total, rows);
            return ((next != start).then_some(next), false);
        }
        let new_hover = arrow_at(mx, my, x, y, h);
        if new_hover != self.hover {
            self.hover = new_hover;
            if new_hover != ArrowHover::None {
                self.next_tick = crate::timer::ticks().saturating_add(INITIAL_DELAY_TICKS);
            }
            return (None, true);
        }
        (None, false)
    }

    /// Handles left-click on the scrollbar (triangles or track).
    /// Returns `Some(new_start)` when the click landed inside the scrollbar.
    pub fn on_click(
        &mut self,
        mx: usize,
        my: usize,
        x: usize,
        y: usize,
        h: usize,
        start: usize,
        total: usize,
        rows: usize,
    ) -> Option<usize> {
        if !(x..x + WIDTH).contains(&mx) || !(y..y + h).contains(&my) {
            return None;
        }
        match arrow_at(mx, my, x, y, h) {
            ArrowHover::Up => {
                self.dragging = false;
                self.hover = ArrowHover::Up;
                self.next_tick = crate::timer::ticks().saturating_add(REPEAT_TICKS);
                Some(wheel(start, -1, total, rows))
            }
            ArrowHover::Down => {
                self.dragging = false;
                self.hover = ArrowHover::Down;
                self.next_tick = crate::timer::ticks().saturating_add(REPEAT_TICKS);
                Some(wheel(start, 1, total, rows))
            }
            ArrowHover::None => {
                self.dragging = true;
                self.hover = ArrowHover::None;
                Some(position(my, y, h, total, rows))
            }
        }
    }

    /// Periodic tick poll: while hovering an up/down triangle, scrolls like the mouse wheel.
    /// Stops immediately once `hover` becomes `ArrowHover::None`.
    pub fn poll_hover(&mut self, start: usize, total: usize, rows: usize) -> Option<usize> {
        let delta = match self.hover {
            ArrowHover::None => return None,
            ArrowHover::Up => -1,
            ArrowHover::Down => 1,
        };
        let now = crate::timer::ticks();
        if now < self.next_tick {
            return None;
        }
        self.next_tick = now.saturating_add(REPEAT_TICKS);
        let next = wheel(start, delta, total, rows);
        (next != start).then_some(next)
    }
}

pub fn arrow_at(mx: usize, my: usize, x: usize, y: usize, h: usize) -> ArrowHover {
    if !(x..x + WIDTH).contains(&mx) || !(y..y + h).contains(&my) || h < BTN_H * 2 + 4 {
        return ArrowHover::None;
    }
    if my < y + BTN_H {
        ArrowHover::Up
    } else if my >= y + h - BTN_H {
        ArrowHover::Down
    } else {
        ArrowHover::None
    }
}

pub fn wheel(start: usize, delta: i8, total: usize, rows: usize) -> usize {
    start
        .saturating_add_signed(delta as isize * 3)
        .min(total.saturating_sub(rows))
}

fn draw_arrow_button(
    canvas: &mut GuiCanvas,
    x: usize,
    y: usize,
    up: bool,
    hovered: bool,
    enabled: bool,
) {
    let bg = if hovered {
        crate::theme::ACCENT
    } else {
        crate::theme::NEUTRAL_300
    };
    let border = if hovered {
        crate::theme::ACCENT_STRONG
    } else {
        crate::theme::NEUTRAL_400
    };
    let fg = if hovered {
        crate::theme::WHITE
    } else if enabled {
        crate::theme::NEUTRAL_800
    } else {
        crate::theme::NEUTRAL_400
    };

    canvas.fill_rect(x, y, WIDTH, BTN_H, bg);
    canvas.fill_rect(x, y, WIDTH, 1, border);
    canvas.fill_rect(x, y + BTN_H - 1, WIDTH, 1, border);
    canvas.fill_rect(x, y, 1, BTN_H, border);
    canvas.fill_rect(x + WIDTH - 1, y, 1, BTN_H, border);

    // 5-row symmetric triangle centered at x + 6 (widths 1, 3, 5, 7, 9)
    let cx = x + WIDTH / 2;
    for r in 0..5usize {
        let half = if up { r } else { 4 - r };
        canvas.fill_rect(cx - half, y + 4 + r, half * 2 + 1, 1, fg);
    }
}

pub fn draw_with_state(
    canvas: &mut GuiCanvas,
    x: usize,
    y: usize,
    h: usize,
    start: usize,
    total: usize,
    rows: usize,
    hover: ArrowHover,
) {
    canvas.fill_rect(x, y, WIDTH, h, crate::theme::SCROLL_TRACK);
    if h < BTN_H * 2 + 8 {
        return;
    }
    let can_up = start > 0;
    let can_down = start + rows < total;
    draw_arrow_button(canvas, x, y, true, hover == ArrowHover::Up, can_up);
    draw_arrow_button(
        canvas,
        x,
        y + h - BTN_H,
        false,
        hover == ArrowHover::Down,
        can_down,
    );

    let track_y = y + BTN_H;
    let track_h = h - BTN_H * 2;
    let thumb = if total <= rows {
        track_h
    } else {
        (rows * track_h / total).max(14).min(track_h)
    };
    let offset = start.min(total.saturating_sub(rows)) * (track_h - thumb)
        / total.saturating_sub(rows).max(1);
    canvas.fill_rect(x + 2, track_y + offset, WIDTH - 4, thumb, crate::theme::NEUTRAL_500);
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
    draw_with_state(canvas, x, y, h, start, total, rows, ArrowHover::None);
}

pub fn position(my: usize, y: usize, h: usize, total: usize, rows: usize) -> usize {
    if h <= BTN_H * 2 {
        return 0;
    }
    let track_y = y + BTN_H;
    let track_h = h - BTN_H * 2;
    let thumb = if total <= rows {
        track_h
    } else {
        (rows * track_h / total).max(14).min(track_h)
    };
    let travel = track_h.saturating_sub(thumb);
    my.saturating_sub(track_y + thumb / 2).min(travel) * total.saturating_sub(rows)
        / travel.max(1)
}
