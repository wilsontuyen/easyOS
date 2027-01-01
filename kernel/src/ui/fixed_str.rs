//! Chuỗi UTF-8 cố định (không heap), dùng chung cho toàn thư viện `src/ui/`.
//! Thay thế 5 bản sao FixedStr từng file (dialog.rs, input_dialog.rs, toast.rs,
//! progress_dialog.rs, text_input.rs) bằng 1 kiểu duy nhất.

#![allow(dead_code)]

use crate::text;

/// Chuỗi UTF-8 cố định độ dài tối đa N byte, luôn cắt đúng ranh giới ký tự.
/// `len` là số byte hợp lệ (luôn nằm đúng ranh giới UTF-8).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FixedStr<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> FixedStr<N> {
    pub const fn new() -> Self {
        Self { bytes: [0; N], len: 0 }
    }

    /// Nội dung dưới dạng `&str` (luôn hợp lệ UTF-8 vì `len` cắt ranh giới).
    pub fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }

    /// Sao chép `s` vào bộ đệm, cắt ở ranh giới UTF-8 gần nhất nếu quá dài.
    pub fn set(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let n = text::prefix_len(s, bytes.len().min(N));
        self.bytes[..n].copy_from_slice(&bytes[..n]);
        self.len = n;
    }

    /// Số byte hợp lệ.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Di chuyển con trỏ về ranh giới UTF-8 ngay trước `cursor` (dùng cho Backspace / Left).
    /// Trả `0` nếu đã ở đầu hoặc buffer rỗng.
    pub fn prev_cursor(&self, cursor: usize) -> usize {
        if cursor == 0 || self.len == 0 {
            return 0;
        }
        let cut = text::previous(&self.bytes[..self.len], cursor);
        if cut < cursor { cut } else { cursor }
    }

    /// Di chuyển con trỏ về ranh giới UTF-8 ngay sau `cursor` (dùng cho Delete / Right).
    /// Trả `self.len` nếu đã ở cuối hoặc buffer rỗng.
    pub fn next_cursor(&self, cursor: usize) -> usize {
        if cursor >= self.len || self.len == 0 {
            return self.len;
        }
        let cut = text::next(&self.bytes[..self.len], cursor);
        if cut > cursor { cut } else { cursor }
    }

    /// Xóa nội dung.
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Chèn ký tự `c` tại vị trí con trỏ (byte offset). Trả `false` nếu đầy.
    /// Con trỏ luôn nằm đúng ranh giới UTF-8; cập nhật `cursor` sau khi chèn.
    pub fn insert_char(&mut self, cursor: &mut usize, c: char) -> bool {
        let mut bytes = [0u8; 4];
        let b = c.encode_utf8(&mut bytes).as_bytes();
        if self.len + b.len() > N {
            return false;
        }
        // Clamp cursor vào ranh giới hợp lệ để tránh panic nếu caller truyền sai.
        *cursor = (*cursor).min(self.len);
        // Dịch phần đuôi sang phải để chừa chỗ tại con trỏ (xử lý đúng vùng chồng lấp).
        self.bytes.copy_within(*cursor..self.len, *cursor + b.len());
        self.bytes[*cursor..*cursor + b.len()].copy_from_slice(b);
        self.len += b.len();
        *cursor += b.len();
        true
    }

    /// Xóa ký tự trước con trỏ (Backspace). Dùng `text::previous` để lùi về
    /// ranh giới UTF-8 trước con trỏ (xử lý đúng dấu tổ hợp tiếng Việt).
    pub fn backspace(&mut self, cursor: &mut usize) {
        if *cursor == 0 || self.len == 0 {
            return;
        }
        let cut = text::previous(&self.bytes[..self.len], *cursor);
        if cut < *cursor {
            let drop = *cursor - cut;
            self.bytes.copy_within(*cursor..self.len, cut);
            self.len -= drop;
            *cursor = cut;
        }
    }

    /// Xóa ký tự tại con trỏ (Delete). Dùng `text::next` để tiến đến ranh
    /// giới UTF-8 sau con trỏ.
    pub fn delete(&mut self, cursor: &mut usize) {
        if *cursor >= self.len || self.len == 0 {
            return;
        }
        let cut = text::next(&self.bytes[..self.len], *cursor);
        if cut > *cursor {
            let drop = cut - *cursor;
            self.bytes.copy_within(cut..self.len, *cursor);
            self.len -= drop;
        }
    }
}

impl<const N: usize> Default for FixedStr<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> core::fmt::Write for FixedStr<N> {
    /// Ghi chuỗi UTF-8 vào cuối bộ đệm, cắt tối đa N byte và luôn dừng đúng
    /// ranh giới ký tự UTF-8 (không bao giờ cắt giữa ký tự đa byte).
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let space = N.saturating_sub(self.len);
        let n = bytes.len().min(space);
        self.bytes[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
        while self.len > 0 && core::str::from_utf8(&self.bytes[..self.len]).is_err() {
            self.len -= 1;
        }
        Ok(())
    }
}
