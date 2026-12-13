---
name: window-frame-adr
description: Quyết định thiết kế cho module crate::ui::window_frame và nâng cấp remote_desktop
metadata:
  type: project
---

- `kernel/src/ui/window_frame.rs` mới: `WindowFrame` (namespace), `TITLE_BAR_H = theme::TITLE_BAR_H (34)`, `WindowChromeFlags` presets standard/dialog/tool_window, `WindowChromeButton`, `WindowFrameEvent`, `WindowFrameLayout`, `WindowFrameState`; hàm `layout/render/on_event`; vẽ khung bo góc, thanh tiêu đề, chữ cắt (`draw_text_clipped`), cụm nút phải `[ _ ] [ □ ] [ X ]`, nút X màu CRITICAL khi hover/pressed. Unit tests trong `#[cfg(test)]`.
- `kernel/src/ui/mod.rs`: `pub mod window_frame;` + re-export.
- `kernel/src/remote_desktop.rs`: dùng `WindowFrame` (`tool_window()`), tiêu đề `tr("Hỗ trợ từ xa")`, lưu frame/visible/minimized/chrome trong static `REMOTE_UI` (Clone, Copy), kéo-thả clamping màn hình, thu nhỏ/đóng, `snapshot()` cho session, `LAST_COPY_TICK: Mutex<Option<u64>>`, sửa 7 lỗi (lock trước signaling, button_rects tách từ id_row/pw_row, ip split_top(20)+rest, BTN_W 92 + gap 8px, Active ưu tiên status, cpu_brand max_ext, seed 6 byte MAC, xóa import ButtonEvent).
- `kernel/src/main.rs`: render_panel dùng snapshot + ui_snapshot; sự kiện chuot trên khung remote window được remote_desktop xử lý riêng (không lan vào Explorer).
- `kernel/src/window_manager.rs`: launch_icon RemoteSupport chỉ init khi chưa có / Disabled / Disconnected, sau đó show(); taskbar có nút "Hỗ trợ từ xa" bấm khôi phục.
- `kernel/src/explorer/mod.rs`, `kernel/src/installer_gui.rs`: các chỗ gọi init()+set_waiting() đổi thành init nếu cần rồi show().

Liên kết: [[audit-kernel-core.md]], [[menu-ho-tro-tu-xa-desktop.md]], [[explorer-module-refactor.md]].
