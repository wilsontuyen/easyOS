//! Easy Remote Desktop modules (Giai đoạn 2/3/4A).
//! Chạy trong kernel-side (Ring 0): cửa sổ điều khiển, client signaling,
//! kênh TCP Relay, mã hóa ChaCha20-Poly1305 + SHA-256, nén JPEG.

pub mod crypto;
pub mod desktop;
pub mod jpeg;
pub mod session;
pub mod signaling;
