//! Thành phần vẽ khung Fluent dùng chung: panel bo góc, thẻ trạng thái (pill)
//! và ô giá trị chỉ đọc. Không phụ thuộc AppContext — chỉ vẽ lên `GuiCanvas`.

use crate::canvas::GuiCanvas;
use crate::text;
use crate::theme;
use crate::ui::geom::Rect;
use crate::ui::SurfaceTone;

/// Vẽ một khung conten bo góc chuẩn Fluent.
/// - Dark: nền `DLG_SURFACE`, viền `DLG_BORDER`, đường sáng 1px cạnh trên `DLG_HIGHLIGHT`.
/// - Light: nền `WHITE`, viền `CONTROL_STROKE`.
/// Bán kính bo: `theme::RADIUS_WINDOW`.
pub fn draw_panel(canvas: &mut GuiCanvas, rect: Rect, tone: SurfaceTone) {
    let r = theme::RADIUS_WINDOW;
    match tone {
        SurfaceTone::Dark => {
            canvas.fill_round_rect(rect.x, rect.y, rect.w, rect.h, r, theme::DLG_SURFACE);
            canvas.stroke_round_rect(rect.x, rect.y, rect.w, rect.h, r, theme::DLG_BORDER);
            // Đường sáng 1px cạnh trên tạo hiệu ứng nổi nhẹ (Fluent dark).
            if rect.h >= 2 && rect.w >= 2 * r {
                canvas.fill_rect(
                    rect.x.saturating_add(r),
                    rect.y.saturating_add(1),
                    rect.w.saturating_sub(2 * r),
                    1,
                    theme::DLG_HIGHLIGHT,
                );
            }
        }
        SurfaceTone::Light => {
            canvas.fill_round_rect(rect.x, rect.y, rect.w, rect.h, r, theme::WHITE);
            canvas.stroke_round_rect(rect.x, rect.y, rect.w, rect.h, r, theme::CONTROL_STROKE);
        }
    }
}

/// Vẽ một thẻ trạng thái bo tròn (pill): chấm tròn màu `fg` bên trái + chữ cắt giữa.
pub fn draw_status_pill(
    canvas: &mut GuiCanvas,
    rect: Rect,
    text: &str,
    bg: theme::Rgb,
    border: theme::Rgb,
    fg: theme::Rgb,
) {
    let r = rect.h / 2;
    canvas.fill_round_rect(rect.x, rect.y, rect.w, rect.h, r, bg);
    canvas.stroke_round_rect(rect.x, rect.y, rect.w, rect.h, r, border);

    // Chấm màu bên trái.
    let dot_r = rect.h.saturating_sub(8) / 2;
    let dot_cx = rect.x.saturating_add(8).saturating_add(dot_r);
    let dot_cy = rect.y.saturating_add(rect.h / 2);
    if dot_r > 0 {
        canvas.fill_round_rect(
            dot_cx.saturating_sub(dot_r),
            dot_cy.saturating_sub(dot_r),
            dot_r.saturating_mul(2),
            dot_r.saturating_mul(2),
            dot_r,
            fg,
        );
    }

    // Chữ canh giữa, cắt nếu quá dài.
    let avail = rect
        .w
        .saturating_sub(16)
        .saturating_sub(dot_r.saturating_mul(2).saturating_add(8));
    let text_x = rect.x.saturating_add(16).saturating_add(dot_r.saturating_mul(2)).saturating_add(8);
    let text_y = rect.y.saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2);
    canvas.draw_text_clipped(text_x, text_y, text, fg, bg, avail);
}

/// Vẽ ô hiển thị giá trị chỉ đọc (không có viền xanh như ô đang focus).
/// - Dark: nền `DLG_FOOTER`, viền `DLG_BORDER`, chữ `WHITE`.
/// - Light: nền `NEUTRAL_200`, viền `CONTROL_STROKE`, chữ `NEUTRAL_900`.
/// Bán kính bo: `theme::RADIUS_CONTROL`.
pub fn draw_readonly_field(canvas: &mut GuiCanvas, rect: Rect, value: &str, tone: SurfaceTone) {
    let r = theme::RADIUS_CONTROL;
    let (bg, border, fg) = match tone {
        SurfaceTone::Dark => (theme::DLG_FOOTER, theme::DLG_BORDER, theme::WHITE),
        SurfaceTone::Light => (theme::NEUTRAL_200, theme::CONTROL_STROKE, theme::NEUTRAL_900),
    };

    canvas.fill_round_rect(rect.x, rect.y, rect.w, rect.h, r, bg);
    canvas.stroke_round_rect(rect.x, rect.y, rect.w, rect.h, r, border);

    let pad = 8;
    let text_x = rect.x.saturating_add(pad);
    let text_y = rect.y.saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2);
    let avail = rect.w.saturating_sub(pad * 2).saturating_sub(4);
    canvas.draw_text_clipped(text_x, text_y, value, fg, bg, avail);
}
