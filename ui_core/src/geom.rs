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
/// Tất cả hệ tọa độ là pixel trên khung hình logic của cửa sổ / màn hình.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_contains() {
        let r = Rect::new(10, 10, 100, 50);
        assert!(r.contains(10, 10));           // trên ranh trên/trái (trong)
        assert!(r.contains(109, 59));          // dưới/phải gần ranh (trong)
        assert!(!r.contains(110, 10));         // ngoài ranh phải
        assert!(!r.contains(10, 60));          // ngoài ranh dưới
        assert!(!r.contains(5, 10));           // ngoài ranh trái
        assert!(!r.contains(10, 5));           // ngoài ranh trên
    }

    #[test]
    fn rect_is_empty() {
        assert!(Rect::new(0, 0, 0, 50).is_empty());
        assert!(Rect::new(0, 0, 100, 0).is_empty());
        assert!(!Rect::new(0, 0, 1, 1).is_empty());
    }

    #[test]
    fn rect_split_top() {
        let r = Rect::new(0, 0, 100, 100);
        let (top, bottom) = r.split_top(30);
        assert_eq!(top, Rect::new(0, 0, 100, 30));
        assert_eq!(bottom, Rect::new(0, 30, 100, 70));
    }

    #[test]
    fn rect_split_top_clamped() {
        let r = Rect::new(0, 0, 100, 20);
        let (top, bottom) = r.split_top(50);
        assert_eq!(top, Rect::new(0, 0, 100, 20));
        assert_eq!(bottom, Rect::new(0, 20, 100, 0));
    }

    #[test]
    fn rect_split_bottom() {
        let r = Rect::new(0, 0, 100, 100);
        let (top, bottom) = r.split_bottom(30);
        assert_eq!(top, Rect::new(0, 0, 100, 70));
        assert_eq!(bottom, Rect::new(0, 70, 100, 30));
    }

    #[test]
    fn rect_split_left() {
        let r = Rect::new(10, 10, 100, 50);
        let (left, right) = r.split_left(30);
        assert_eq!(left, Rect::new(10, 10, 30, 50));
        assert_eq!(right, Rect::new(40, 10, 70, 50));
    }

    #[test]
    fn rect_split_right() {
        let r = Rect::new(10, 10, 100, 50);
        let (left, right) = r.split_right(30);
        assert_eq!(left, Rect::new(10, 10, 70, 50));
        assert_eq!(right, Rect::new(80, 10, 30, 50));
    }

    #[test]
    fn rect_center_in() {
        let child = Rect::new(0, 0, 20, 10);
        let parent = Rect::new(100, 100, 200, 200);
        let c = child.center_in(parent);
        assert_eq!(c, Rect::new(190, 195, 20, 10));
    }

    #[test]
    fn rect_intersection() {
        let a = Rect::new(0, 0, 50, 50);
        let b = Rect::new(30, 30, 50, 50);
        assert_eq!(a.intersection(b), Rect::new(30, 30, 20, 20));

        let c = Rect::new(100, 100, 10, 10);
        assert_eq!(a.intersection(c), Rect::new(100, 100, 0, 0));
    }

    #[test]
    fn rect_union() {
        let a = Rect::new(0, 0, 50, 50);
        let b = Rect::new(30, 30, 50, 50);
        assert_eq!(a.union(b), Rect::new(0, 0, 80, 80));
    }

    #[test]
    fn rect_inset() {
        let r = Rect::new(10, 10, 100, 100);
        let inner = r.inset(10);
        assert_eq!(inner, Rect::new(20, 20, 80, 80));

        // Không bao giờ nhỏ hơn 0.
        let tiny = Rect::new(0, 0, 5, 5).inset(10);
        assert!(tiny.w == 0 || tiny.h == 0);
        assert!(!tiny.contains(0, 0));
    }

    #[test]
    fn contains_is_half_open() {
        let r = Rect::new(10, 20, 100, 50);
        assert!(r.contains(10, 20));
        assert!(r.contains(109, 69));
        assert!(!r.contains(9, 20));
        assert!(!r.contains(110, 20));
        assert!(!r.contains(10, 70));
        assert!(!Rect::new(10, 20, 0, 50).contains(10, 20));
    }

    #[test]
    fn inset_and_splits_never_underflow() {
        let r = Rect::new(10, 10, 20, 10);
        let shrunk = r.inset(50);
        assert!(shrunk.is_empty());

        let (top, bottom) = r.split_top(100);
        assert_eq!(top, r);
        assert!(bottom.is_empty());

        let (left, right) = r.split_right(100);
        assert!(left.is_empty());
        assert_eq!(right, r);
    }

    #[test]
    fn split_preserves_total_dimensions() {
        let r = Rect::new(5, 10, 100, 80);
        let (t, b) = r.split_top(30);
        assert_eq!(t, Rect::new(5, 10, 100, 30));
        assert_eq!(b, Rect::new(5, 40, 100, 50));

        let (l, ri) = r.split_left(40);
        assert_eq!(l, Rect::new(5, 10, 40, 80));
        assert_eq!(ri, Rect::new(45, 10, 60, 80));
    }

    #[test]
    fn center_intersection_and_union() {
        let parent = Rect::new(0, 0, 800, 600);
        let child = Rect::new(0, 0, 200, 100).center_in(parent);
        assert_eq!(child, Rect::new(300, 250, 200, 100));

        let a = Rect::new(0, 0, 50, 50);
        let b = Rect::new(25, 25, 50, 50);
        assert_eq!(a.intersection(b), Rect::new(25, 25, 25, 25));
        assert_eq!(a.union(b), Rect::new(0, 0, 75, 75));
        assert!(a.intersection(Rect::new(100, 100, 10, 10)).is_empty());
    }
}
