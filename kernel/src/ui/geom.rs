//! Kiểu nền tảng cho giao diện Easy OS: điểm (`Point`) và hình chữ nhật (`Rect`).
//!
//! Mọi widget chia bố cục qua `Rect` thay vì tính thủ công
//! `(b.x..b.x + b.w).contains(&mx)`. Các phép toán dùng số saturating để
//! không bao giờ bị underflow, dù gọi với giá trị bất kỳ — quan trọng vì
//! GUI kernel chạy trên ngăn syscall 16 KiB, không được panics vì cắt vùng.

#![allow(dead_code)]

/// Một điểm trên màn hình (tọa độ pixel).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub struct Point {
    pub x: usize,
    pub y: usize,
}

impl Point {
    pub const fn new(x: usize, y: usize) -> Self {
        Self { x, y }
    }
}

/// Hình chữ nhật trục trùng: góc trên trái (x, y), kích thước (w, h).
/// Tất cả hệ toạ độ là pixel trên khung hình logic của cửa sổ / màn hình.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub const fn new(x: usize, y: usize, w: usize, h: usize) -> Self {
        Self { x, y, w, h }
    }

    /// `true` nếu điểm `(px, py)` nằm trong vùng (ranh phải/dưới thuộc ngoài).
    pub const fn contains(&self, px: usize, py: usize) -> bool {
        px >= self.x
            && px < self.x.saturating_add(self.w)
            && py >= self.y
            && py < self.y.saturating_add(self.h)
    }

    /// Góc trên trái của vùng.
    pub const fn top_left(&self) -> Point {
        Point::new(self.x, self.y)
    }

    /// Góc dưới phải *ngoài* vùng (vẽ kết thúc trước điểm này).
    pub const fn bottom_right(&self) -> Point {
        Point::new(
            self.x.saturating_add(self.w),
            self.y.saturating_add(self.h),
        )
    }

    /// `true` nếu vùng rỗng (rộng 0 hoặc cao 0).
    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// Co về phía trong `pad` pixel trên mỗi cạnh, giữ nằm trong vùng gốc và
    /// không bao giờ giảm kích thước dưới 0.
    pub fn inset(self, pad: usize) -> Self {
        let right = self.x.saturating_add(self.w);
        let bottom = self.y.saturating_add(self.h);
        let x = self.x.saturating_add(pad).min(right);
        let y = self.y.saturating_add(pad).min(bottom);
        let w = right.saturating_sub(x).saturating_sub(pad);
        let h = bottom.saturating_sub(y).saturating_sub(pad);
        Self { x, y, w, h }
    }

    /// Cắt lát trên cao `height`; trả về (lát trên, phần còn lại bên dưới).
    pub fn split_top(self, height: usize) -> (Rect, Rect) {
        let h = height.min(self.h);
        let top = Rect::new(self.x, self.y, self.w, h);
        let bottom = Rect::new(
            self.x,
            self.y.saturating_add(h),
            self.w,
            self.h.saturating_sub(h),
        );
        (top, bottom)
    }

    /// Cắt lát dưới cao `height`; trả về (phần còn lại bên trên, lát dưới).
    pub fn split_bottom(self, height: usize) -> (Rect, Rect) {
        let h = height.min(self.h);
        let top = Rect::new(self.x, self.y, self.w, self.h.saturating_sub(h));
        let bottom = Rect::new(
            self.x,
            self.y.saturating_add(top.h),
            self.w,
            h,
        );
        (top, bottom)
    }

    /// Cắt lát bên trái rộng `width`; trả về (lát trái, phần còn lại bên phải).
    pub fn split_left(self, width: usize) -> (Rect, Rect) {
        let w = width.min(self.w);
        let left = Rect::new(self.x, self.y, w, self.h);
        let right = Rect::new(
            self.x.saturating_add(w),
            self.y,
            self.w.saturating_sub(w),
            self.h,
        );
        (left, right)
    }

    /// Cắt lát bên phải rộng `width`; trả về (phần còn lại bên trái, lát phải).
    pub fn split_right(self, width: usize) -> (Rect, Rect) {
        let w = width.min(self.w);
        let left = Rect::new(
            self.x,
            self.y,
            self.w.saturating_sub(w),
            self.h,
        );
        let right = Rect::new(
            self.x.saturating_add(self.w.saturating_sub(w)),
            self.y,
            w,
            self.h,
        );
        (left, right)
    }

    /// Canh giữa vùng `self` bên trong `parent` (giữ nguyên kích thước `self`).
    pub fn center_in(self, parent: Rect) -> Self {
        let x = parent.x + (parent.w.saturating_sub(self.w)) / 2;
        let y = parent.y + (parent.h.saturating_sub(self.h)) / 2;
        Self { x, y, w: self.w, h: self.h }
    }

    /// Vùng chung của hai hình chữ nhật (có thể rỗng nếu không chồng nhau).
    pub fn intersection(self, other: Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self
            .x
            .saturating_add(self.w)
            .min(other.x.saturating_add(other.w));
        let bottom = self
            .y
            .saturating_add(self.h)
            .min(other.y.saturating_add(other.h));
        Rect::new(x, y, right.saturating_sub(x), bottom.saturating_sub(y))
    }

    /// Hình chữ nhật nhỏ nhất bao hai vùng.
    pub fn union(self, other: Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self
            .x
            .saturating_add(self.w)
            .max(other.x.saturating_add(other.w));
        let bottom = self
            .y
            .saturating_add(self.h)
            .max(other.y.saturating_add(other.h));
        Rect::new(x, y, right.saturating_sub(x), bottom.saturating_sub(y))
    }
}
