use crate::canvas::GuiCanvas;
use crate::installer_gui;
use crate::serial_println;

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum DesktopIcon {
    None,
    MySystem,
    EasyNote,
    SystemLog,
    InstallSetup,
    RemoteSupport,
}

pub fn draw_desktop_icons(canvas: &mut GuiCanvas, selected_icon: DesktopIcon) {
    serial_println!("[GUI] draw_desktop_icons start");
    // 1. Icon 1: My System tại (20, 20)
    serial_println!("[GUI] icon1 fill_rect");
    if selected_icon == DesktopIcon::MySystem {
        canvas.fill_round_rect_alpha(20, 20, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 28);
        canvas.stroke_round_rect_alpha(20, 20, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 70);
    }
    // Vỏ màn hình Monitor (Fluent rounded tile)
    canvas.fill_round_rect(46, 26, 44, 30, 4, crate::theme::NEUTRAL_700);
    canvas.stroke_round_rect(46, 26, 44, 30, 4, crate::theme::NEUTRAL_400);
    // Màn hình hiển thị
    canvas.fill_round_rect(49, 29, 38, 24, 2, crate::theme::ACCENT_MID);
    canvas.fill_round_rect(53, 33, 16, 12, 2, crate::theme::ACCENT_LIGHT);
    // Chân đế Monitor
    canvas.fill_rect(65, 56, 6, 5, crate::theme::NEUTRAL_400);
    canvas.fill_round_rect(57, 61, 22, 3, 1, crate::theme::NEUTRAL_300);
    // Tên Icon
    let label = crate::i18n::tr("Máy tính");
    let label_x = 20 + 96usize.saturating_sub(GuiCanvas::text_width(label)) / 2;
    canvas.draw_text_shadowed(label_x, 72, label, crate::theme::WHITE);

    // 2. Icon 2: Easy Setup tại (20, 116) - thẳng hàng lưới dọc dưới "Máy tính"
    if installer_gui::is_setup_available() {
        let selected_setup = selected_icon == DesktopIcon::InstallSetup;
        if selected_setup {
            canvas.fill_round_rect_alpha(20, 116, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 28);
            canvas.stroke_round_rect_alpha(20, 116, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 70);
        }
        canvas.fill_round_rect(46, 122, 44, 34, 4, crate::theme::NEUTRAL_700);
        canvas.stroke_round_rect(46, 122, 44, 34, 4, crate::theme::NEUTRAL_400);
        canvas.fill_round_rect(50, 146, 36, 6, 2, crate::theme::NEUTRAL_900);
        canvas.fill_rect(53, 148, 8, 2, crate::theme::SUCCESS_MINT);
        canvas.fill_rect(65, 127, 6, 10, crate::theme::ACCENT_LIGHT);
        canvas.fill_rect(61, 135, 14, 3, crate::theme::ACCENT_LIGHT);
        canvas.fill_rect(64, 138, 8, 3, crate::theme::ACCENT_LIGHT);
        let setup_lbl = crate::i18n::tr("Cài đặt");
        let setup_lx = 20 + 96usize.saturating_sub(GuiCanvas::text_width(setup_lbl)) / 2;
        canvas.draw_text_shadowed(setup_lx, 166, setup_lbl, crate::theme::WHITE);
    }

    // 3. Icon 3: Hỗ trợ từ xa tại (20, remote_y) — ngay dưới "Cài đặt" (nếu có), không thì kế vị y = 116.
    let remote_y = if installer_gui::is_setup_available() { 212 } else { 116 };
    if selected_icon == DesktopIcon::RemoteSupport {
        canvas.fill_round_rect_alpha(20, remote_y, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 28);
        canvas.stroke_round_rect_alpha(20, remote_y, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 70);
    }
    // Vẽ icon 2 màn hình kết nối từ xa
    canvas.fill_round_rect(42, remote_y + 6, 36, 24, 4, crate::theme::ACCENT_DARK);
    canvas.stroke_round_rect(42, remote_y + 6, 36, 24, 4, crate::theme::ACCENT_LIGHT);
    canvas.fill_round_rect(54, remote_y + 18, 36, 24, 4, crate::theme::TEAL_700);
    canvas.stroke_round_rect(54, remote_y + 18, 36, 24, 4, crate::theme::SUCCESS_MINT);

    let remote_lbl = crate::i18n::tr("Hỗ trợ từ xa");
    let remote_lx = 20 + 96usize.saturating_sub(GuiCanvas::text_width(remote_lbl)) / 2;
    canvas.draw_text_shadowed(remote_lx, remote_y + 50, remote_lbl, crate::theme::WHITE);
    serial_println!("[GUI] draw_desktop_icons done");
}

// Vẽ nền Desktop và Icon: My System
pub fn draw_desktop(
    canvas: &mut GuiCanvas,
    screen_w: usize,
    screen_h: usize,
    selected_icon: DesktopIcon,
) {
    serial_println!("[GUI] draw_desktop start");
    canvas.fill_wallpaper(0, 0, screen_w, screen_h);
    serial_println!("[GUI] fill_rect done");
    draw_desktop_icons(canvas, selected_icon);
    serial_println!("[GUI] draw_desktop_icons done");
}

