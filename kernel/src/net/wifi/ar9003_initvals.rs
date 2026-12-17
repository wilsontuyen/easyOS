//! Bảng thanh khởi tạo phần cứng 2.4 GHz HT20 tối giản cho họ **AR9003** (AR938x, AR9485,
//! AR9462, QCA9565), đối chiếu Linux `ar9300_2p2_initvals.h`, `ar9462_2p0_initvals.h`,
//! `ar9565_1p0_initvals.h`.
//!
//! Chỉ giữ cột `modesIndex = 4` (2.4 GHz HT20) để kiểm soát dung lượng nhịp kernel.
//! MAC/BB/Radio chung của AR9003 tái bảng AR9485 đã kiểm chứng (`ar9485_initvals.rs`);
//! file này chỉ chứa các phần **bên ngoài chip** (DPLL/synth/PMU/XTAL) và giá trị tham chiếu
//! cho AR938x/AR9462/QCA9565 — đánh dấu `THAM CHIẾU`, cần xác nhận trên máy thật trước
//! khi đưa vào sản xuất.

#![allow(dead_code)]

/// Thanh DPLL/synth/PMU tham chiếu cho AR938x (2T2R, XTAL 40 MHzTyp) — 2.4 GHz HT20.
/// Giá trị dưới đây được lấy theo cấu trúc AR9003 và cần retune trên máy thật AR938x.
pub const AR938X_DPLL_SYNTH_2G20: &[(u32, u32)] = &[
    (0x16080, 0x00080000),
    (0x16084, 0x0e48048c),
    (0x16088, 0x14214514),
    (0x1608c, 0x119f081e),
    (0x16090, 0x24926490),
    (0x16098, 0xd28b3330),
    (0x16100, 0x04cb0001),
    (0x16104, 0xfff80015),
    (0x16108, 0x00080010),
    (0x16144, 0x01884080),
    (0x16148, 0x00008040),
    (0x16180, 0x052b_1800), // AR_CH0_BB_DPLL1 (tham chiếu)
    (0x16184, 0x0040_2010), // AR_CH0_BB_DPLL2 (tham chiếu)
    (0x16188, 0x0006_2300), // AR_CH0_BB_DPLL3 (tham chiếu)
    (0x16290, 0x4b96210f), // AR_CH0_XTAL
    (0x16c40, 0x13188278), // AR_PHY_PMU1
    (0x16c44, 0x12000000), // AR_PHY_PMU2
];

/// Thanh DPLL/synth/PMU tham chiếu cho AR9462 (2T2R) — 2.4 GHz HT20.
pub const AR9462_DPLL_SYNTH_2G20: &[(u32, u32)] = &[
    (0x16080, 0x00080000),
    (0x16084, 0x0e48048c),
    (0x16088, 0x14214514),
    (0x1608c, 0x119f081e),
    (0x16090, 0x24926490),
    (0x16098, 0xd28b3330),
    (0x16100, 0x04cb0001),
    (0x16104, 0xfff80015),
    (0x16108, 0x00080010),
    (0x16144, 0x01884080),
    (0x16148, 0x00008040),
    (0x16180, 0x052b_1800), // tham chiếu
    (0x16184, 0x0040_2010), // tham chiếu
    (0x16188, 0x0006_2300), // tham chiếu
    (0x16290, 0x4b96210f),
    (0x16c40, 0x13188278),
    (0x16c44, 0x12000000),
];

/// Thanh DPLL/synth/PMU tham chiếu cho QCA9565/AR9565 (1T1R SoC) — 2.4 GHz HT20.
pub const QCA9565_DPLL_SYNTH_2G20: &[(u32, u32)] = &[
    (0x16080, 0x00080000),
    (0x16084, 0x0e48048c),
    (0x16088, 0x14214514),
    (0x1608c, 0x119f081e),
    (0x16090, 0x24926490),
    (0x16098, 0xd28b3330),
    (0x16100, 0x04cb0001),
    (0x16104, 0xfff80015),
    (0x16108, 0x00080010),
    (0x16144, 0x01884080),
    (0x16148, 0x00008040),
    (0x16180, 0x052b_1800), // tham chiếu
    (0x16184, 0x0040_2010), // tham chiếu
    (0x16188, 0x0006_2300), // tham chiếu
    (0x16290, 0x4b96210f),
    (0x16c40, 0x13188278),
    (0x16c44, 0x12000000),
];

/// Trả về bảng overlay DPLL/synth/PMU 2.4 GHz HT20 của một chip AR9003.
/// `None` cho AR9485 (PLL đã lập trình bằng `init_ar9485_pll` riêng, không qua INI).
pub const fn ar9003_dpll_synth_2g20(chip: u32) -> Option<&'static [(u32, u32)]> {
    match chip {
        0x1C0 => Some(AR938X_DPLL_SYNTH_2G20), // AR938x
        0x280 => Some(AR9462_DPLL_SYNTH_2G20), // AR9462
        0x2C0 => Some(QCA9565_DPLL_SYNTH_2G20), // QCA9565
        _ => None,
    }
}
