//! Shared text clipboard inside Easy OS.
use crate::vfs::PATH_CAPACITY;
use spin::Mutex;
struct Clipboard {
    bytes: [u8; PATH_CAPACITY],
    len: usize,
}
static TEXT: Mutex<Clipboard> = Mutex::new(Clipboard {
    bytes: [0; PATH_CAPACITY],
    len: 0,
});
pub fn set(value: &str) -> Result<(), &'static str> {
    if value.len() > PATH_CAPACITY {
        return Err("Dữ liệu vượt dung lượng bộ nhớ tạm.");
    }
    let mut text = TEXT.lock();
    text.bytes[..value.len()].copy_from_slice(value.as_bytes());
    text.len = value.len();
    Ok(())
}
pub fn with_text<T>(read: impl FnOnce(&str) -> T) -> T {
    let text = TEXT.lock();
    read(core::str::from_utf8(&text.bytes[..text.len]).unwrap_or(""))
}
