//! Easy OS design tokens — Windows 11 (Fluent) inspired.
//!
//! Every GUI colour in the kernel comes from this file. The `palette` names
//! keep the original Tailwind-style roles of the old hard-coded literals so a
//! retheme only needs new values here; the semantic tokens below describe the
//! Fluent window chrome, taskbar and desktop that the window manager draws.

pub type Rgb = (u8, u8, u8);

// ---------------------------------------------------------------------------
// Neutral ramp (Fluent uses neutral greys instead of the old blue-tinted slate)
// ---------------------------------------------------------------------------
pub const WHITE: Rgb = (0xFF, 0xFF, 0xFF);
pub const BLACK: Rgb = (0x00, 0x00, 0x00);
pub const NEUTRAL_50: Rgb = (0xFA, 0xFA, 0xFA);
pub const NEUTRAL_100: Rgb = (0xF3, 0xF3, 0xF3);
pub const NEUTRAL_200: Rgb = (0xE8, 0xE8, 0xE8);
pub const NEUTRAL_300: Rgb = (0xD6, 0xD6, 0xD6);
pub const NEUTRAL_400: Rgb = (0x8A, 0x8A, 0x8A);
pub const NEUTRAL_500: Rgb = (0x61, 0x61, 0x61);
pub const NEUTRAL_600: Rgb = (0x4A, 0x4A, 0x4A);
pub const NEUTRAL_700: Rgb = (0x3B, 0x3B, 0x3B);
pub const NEUTRAL_800: Rgb = (0x2B, 0x2B, 0x2B);
pub const NEUTRAL_900: Rgb = (0x1B, 0x1B, 0x1B);

// ---------------------------------------------------------------------------
// Accent (Windows default blue)
// ---------------------------------------------------------------------------
pub const ACCENT: Rgb = (0x00, 0x67, 0xC0);
pub const ACCENT_STRONG: Rgb = (0x00, 0x5A, 0xB4);
pub const ACCENT_DARK: Rgb = (0x00, 0x4F, 0x9E);
pub const ACCENT_DEEP: Rgb = (0x00, 0x3E, 0x92);
pub const ACCENT_MID: Rgb = (0x00, 0x78, 0xD4);
pub const ACCENT_LIGHT: Rgb = (0x4C, 0xC2, 0xFF);
pub const ACCENT_SUBTLE: Rgb = (0xDB, 0xEA, 0xF8);
pub const ACCENT_TINT: Rgb = (0xE5, 0xF1, 0xFB);
pub const ACCENT_PALE: Rgb = (0x99, 0xEB, 0xFF);
pub const BLUE_500: Rgb = (0x3B, 0x82, 0xF6);
pub const BLUE_300: Rgb = (0x93, 0xC5, 0xFD);
pub const SKY_200: Rgb = (0xBA, 0xE6, 0xFD);
pub const SKY_300: Rgb = (0x7D, 0xD3, 0xFC);
pub const SKY_700: Rgb = (0x03, 0x69, 0xA1);
pub const NAVY_700: Rgb = (0x1D, 0x4E, 0x89);
pub const SELECTION_SOFT: Rgb = (0xCF, 0xE4, 0xFC);
pub const SURFACE_COOL: Rgb = (0xF0, 0xF0, 0xF0);
pub const SCROLL_TRACK: Rgb = (0xE6, 0xE6, 0xE6);

// ---------------------------------------------------------------------------
// Status colours
// ---------------------------------------------------------------------------
pub const CRITICAL: Rgb = (0xC4, 0x2B, 0x1C);
pub const CRITICAL_DARK: Rgb = (0xA4, 0x26, 0x2C);
pub const CRITICAL_BG: Rgb = (0xFD, 0xE7, 0xE9);
pub const CRITICAL_LIGHT: Rgb = (0xF0, 0x6A, 0x6A);
pub const ROSE_400: Rgb = (0xFB, 0x71, 0x85);
pub const SUCCESS: Rgb = (0x0F, 0x7B, 0x0F);
pub const SUCCESS_BRIGHT: Rgb = (0x10, 0xB9, 0x81);
pub const SUCCESS_LIGHT: Rgb = (0x6E, 0xE7, 0xB7);
pub const SUCCESS_MINT: Rgb = (0x34, 0xD3, 0x99);
pub const SUCCESS_PALE: Rgb = (0xCC, 0xFB, 0xF1);
pub const GREEN_500: Rgb = (0x22, 0xC5, 0x5E);
pub const GREEN_300: Rgb = (0x86, 0xEF, 0xAC);
pub const TEAL_600: Rgb = (0x0D, 0x94, 0x88);
pub const TEAL_700: Rgb = (0x0F, 0x76, 0x6E);
pub const CAUTION: Rgb = (0xF5, 0x9E, 0x0B);
pub const CAUTION_DARK: Rgb = (0xD9, 0x77, 0x06);
pub const CAUTION_DEEP: Rgb = (0xB4, 0x53, 0x09);
pub const CAUTION_TEXT: Rgb = (0x9D, 0x5D, 0x00);
pub const AMBER_400: Rgb = (0xFB, 0xBF, 0x24);
pub const YELLOW_300: Rgb = (0xFD, 0xE0, 0x47);
pub const YELLOW_200: Rgb = (0xFE, 0xF0, 0x8A);

// ---------------------------------------------------------------------------
// Dark surfaces (start menu, context menus, flyouts) — Fluent dark mode
// ---------------------------------------------------------------------------
pub const FLYOUT_BG: Rgb = (0x2C, 0x2C, 0x2C);
pub const FLYOUT_HOVER: Rgb = (0x3A, 0x3A, 0x3A);
pub const FLYOUT_PRESSED: Rgb = (0x45, 0x45, 0x45);
pub const FLYOUT_SELECTED: Rgb = (0x00, 0x4C, 0x87);
pub const FLYOUT_DEEP: Rgb = (0x20, 0x20, 0x20);
pub const FLYOUT_RAISED: Rgb = (0x32, 0x32, 0x32);
pub const DESKTOP_SOLID: Rgb = (0x0B, 0x1E, 0x3F);
pub const DESKTOP_SELECTED: Rgb = (0x1C, 0x3A, 0x66);
pub const SHADOW: Rgb = (0x10, 0x10, 0x10);
pub const SHADOW_DEEP: Rgb = (0x08, 0x08, 0x08);
pub const START_BUTTON: Rgb = (0x24, 0x24, 0x24);

// ---------------------------------------------------------------------------
// Dialog — Windows 11 Fluent Dark surfaces & button tokens
// ---------------------------------------------------------------------------
pub const DLG_SURFACE: Rgb = (0x2C, 0x2C, 0x2C);
pub const DLG_FOOTER: Rgb = (0x20, 0x20, 0x20);
pub const DLG_BORDER: Rgb = (0x43, 0x43, 0x43);
pub const DLG_HIGHLIGHT: Rgb = (0x5C, 0x5C, 0x5C);
pub const DLG_DIVIDER: Rgb = (0x38, 0x38, 0x38);
pub const DLG_TEXT: Rgb = (0xE4, 0xE4, 0xE7);
pub const DLG_MUTED: Rgb = (0x8A, 0x8A, 0x8A);

pub const BTN_PRIMARY: Rgb = (0x00, 0x78, 0xD4);
pub const BTN_PRIMARY_TOP: Rgb = (0x4D, 0xA6, 0xF0);
pub const BTN_SECONDARY: Rgb = (0x32, 0x32, 0x32);
pub const BTN_SECONDARY_TOP: Rgb = (0x45, 0x45, 0x45);
pub const BTN_DANGER: Rgb = (0xC4, 0x2B, 0x1C);
pub const BTN_DANGER_TOP: Rgb = (0xE4, 0x6C, 0x62);

pub const ICON_INFO_BG: Rgb = (0x1D, 0x32, 0x47);
pub const ICON_INFO_FG: Rgb = (0x60, 0xCD, 0xFF);
pub const ICON_WARN_BG: Rgb = (0x3E, 0x33, 0x1D);
pub const ICON_WARN_FG: Rgb = (0xFC, 0xE1, 0x00);
pub const ICON_ERR_BG: Rgb = (0x42, 0x20, 0x23);
pub const ICON_ERR_FG: Rgb = (0xFF, 0x99, 0xA4);

// ---------------------------------------------------------------------------
// Window chrome (Mica light)
// ---------------------------------------------------------------------------
pub const WINDOW_BG: Rgb = (0xF3, 0xF3, 0xF3);
pub const TOOLBAR_BG: Rgb = (0xF3, 0xF3, 0xF3);
pub const TITLE_BG_ACTIVE: Rgb = (0xEE, 0xF1, 0xF6);
pub const TITLE_BG_INACTIVE: Rgb = (0xF9, 0xF9, 0xF9);
pub const TITLE_TEXT: Rgb = (0x1B, 0x1B, 0x1B);
pub const TITLE_TEXT_INACTIVE: Rgb = (0x8A, 0x8A, 0x8A);
pub const WINDOW_STROKE: Rgb = (0xB8, 0xB8, 0xB8);
pub const WINDOW_STROKE_ACTIVE: Rgb = (0x6C, 0x8E, 0xBF);
pub const CAPTION_HOVER: Rgb = (0xE0, 0xE3, 0xE8);
pub const CAPTION_CLOSE_HOVER: Rgb = (0xC4, 0x2B, 0x1C);
pub const CONTROL_BG: Rgb = (0xFD, 0xFD, 0xFD);
pub const CONTROL_STROKE: Rgb = (0xD0, 0xD0, 0xD0);
pub const CONTROL_STROKE_BOTTOM: Rgb = (0xB4, 0xB4, 0xB4);
pub const CONTROL_TEXT: Rgb = (0x1B, 0x1B, 0x1B);

pub const RADIUS_WINDOW: usize = 8;
pub const RADIUS_CONTROL: usize = 4;
pub const TITLE_BAR_H: usize = 34;
pub const CAPTION_BUTTON_W: usize = 46;
pub const WINDOW_SHADOW_BLUR: usize = 18;
pub const WINDOW_SHADOW_ALPHA: u8 = 70;
pub const POPUP_SHADOW_BLUR: usize = 10;
pub const POPUP_SHADOW_ALPHA: u8 = 70;

/// Chiều cao taskbar (dùng chung bởi window_manager.rs và ui/dialogs/toast.rs).
pub const TASKBAR_H: usize = 32;

// ---------------------------------------------------------------------------
// Taskbar (dark acrylic over the wallpaper)
// ---------------------------------------------------------------------------
pub const TASKBAR_TINT: Rgb = (0x1C, 0x1C, 0x1C);
pub const TASKBAR_ALPHA: u8 = 222;
pub const TASKBAR_STROKE: Rgb = (0x3C, 0x3C, 0x3C);
pub const TASKBAR_TEXT: Rgb = (0xFF, 0xFF, 0xFF);
pub const TASKBAR_TEXT_DIM: Rgb = (0xC8, 0xC8, 0xC8);
pub const TASKBAR_ITEM_ACTIVE_ALPHA: u8 = 34;
pub const TASKBAR_ITEM_ALPHA: u8 = 14;
pub const TASKBAR_INDICATOR: Rgb = (0x4C, 0xC2, 0xFF);
pub const TASKBAR_INDICATOR_DIM: Rgb = (0x9A, 0x9A, 0x9A);
pub const NOTICE_TEXT: Rgb = (0xFF, 0xC8, 0x3D);

// ---------------------------------------------------------------------------
// Desktop wallpaper ("Bloom"-like deep blue with soft glows)
// ---------------------------------------------------------------------------
const WALL_TOP: Rgb = (0x0A, 0x22, 0x4E);
const WALL_BOTTOM: Rgb = (0x03, 0x0B, 0x22);
const GLOW_MAIN: Rgb = (0x2F, 0x86, 0xF0);
const GLOW_SECOND: Rgb = (0x6C, 0x52, 0xE8);
const GLOW_THIRD: Rgb = (0x15, 0xB8, 0xE8);

/// 4x4 ordered-dither matrix (values 0..15) to hide gradient banding.
const BAYER4: [[i32; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

#[inline(always)]
fn mix_i(a: i32, b: i32, t: i32) -> i32 {
    // t in 0..=4096
    a + (((b - a) * t) >> 12)
}

/// Squared-distance falloff (no sqrt): returns 0..=4096.
#[inline(always)]
fn glow(px: i64, py: i64, cx: i64, cy: i64, rx: i64, ry: i64) -> i32 {
    if rx <= 0 || ry <= 0 {
        return 0;
    }
    let dx = px - cx;
    let dy = py - cy;
    // Normalised squared distance scaled by 4096.
    let d2 = (dx * dx * 4096) / (rx * rx) + (dy * dy * 4096) / (ry * ry);
    if d2 >= 4096 {
        return 0;
    }
    let f = 4096 - d2; // linear in d^2
    ((f * f) >> 12) as i32 // smoother falloff
}

/// Deterministic wallpaper colour for a physical pixel. Pure function of the
/// position and the screen size, so any region can be repainted on its own.
#[inline(always)]
pub fn wallpaper_pixel(x: usize, y: usize, w: usize, h: usize) -> Rgb {
    let w = w.max(1) as i64;
    let h = h.max(1) as i64;
    let px = x as i64;
    let py = y as i64;
    let t = ((py * 4096) / h) as i32;
    let mut r = mix_i(WALL_TOP.0 as i32, WALL_BOTTOM.0 as i32, t) << 4;
    let mut g = mix_i(WALL_TOP.1 as i32, WALL_BOTTOM.1 as i32, t) << 4;
    let mut b = mix_i(WALL_TOP.2 as i32, WALL_BOTTOM.2 as i32, t) << 4;

    let g1 = glow(px, py, w * 62 / 100, h * 58 / 100, w * 46 / 100, h * 62 / 100) * 3 / 4;
    let g2 = glow(px, py, w * 80 / 100, h * 28 / 100, w * 30 / 100, h * 40 / 100) / 2;
    let g3 = glow(px, py, w * 38 / 100, h * 82 / 100, w * 34 / 100, h * 30 / 100) * 2 / 5;
    for (gv, c) in [(g1, GLOW_MAIN), (g2, GLOW_SECOND), (g3, GLOW_THIRD)] {
        if gv > 0 {
            r = mix_i(r, (c.0 as i32) << 4, gv);
            g = mix_i(g, (c.1 as i32) << 4, gv);
            b = mix_i(b, (c.2 as i32) << 4, gv);
        }
    }
    let d = BAYER4[y & 3][x & 3];
    let q = |v: i32| ((v + d) >> 4).clamp(0, 255) as u8;
    (q(r), q(g), q(b))
}

/// Alpha-blend `top` over `base` (alpha 0..=255).
#[inline(always)]
pub fn blend(base: Rgb, top: Rgb, alpha: u8) -> Rgb {
    let a = alpha as u16;
    let ia = 255 - a;
    (
        ((top.0 as u16 * a + base.0 as u16 * ia + 127) / 255) as u8,
        ((top.1 as u16 * a + base.1 as u16 * ia + 127) / 255) as u8,
        ((top.2 as u16 * a + base.2 as u16 * ia + 127) / 255) as u8,
    )
}

/// Taskbar acrylic colour at a physical pixel.
#[inline(always)]
pub fn taskbar_pixel(x: usize, y: usize, w: usize, h: usize) -> Rgb {
    blend(wallpaper_pixel(x, y, w, h), TASKBAR_TINT, TASKBAR_ALPHA)
}
