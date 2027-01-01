//! Build script: nhúng icon `bie-studio.ico` vào `bie-studio.exe` trên Windows.
//! Dùng `winresource` (không cần C toolchain) để thiết lập icon trên
//! Windows Explorer và Taskbar.
//! Đồng thời sinh `src/generated_icon_data.rs` chứa dữ liệu RGBA của logo
//! để egui dùng làm icon cửa sổ GUI.

fn main() {
    // Chỉ chạy trên Windows.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    use std::path::PathBuf;

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // assets/ nằm một cấp trên crate (tại bie-ecosystem/bie-studio/assets/).
    let ico_path = manifest_dir.join("..").join("assets").join("bie-studio.ico");

    // 1. Nhúng ICO làm icon ứng dụng Windows.
    if ico_path.exists() {
        let ico_str = ico_path.to_str().expect("ico path not valid UTF-8");
        winresource::WindowsResource::new()
            .set_icon(ico_str)
            .compile()
            .expect("Khong the nhung icon .ico vao .rsrc cua bie-studio.exe");
        println!("cargo:rerun-if-changed=assets/bie-studio.ico");
    } else {
        eprintln!("CANH BAO: khong tim thay assets/bie-studio.ico, exe se khong co icon");
    }

    println!("cargo:rerun-if-changed=build.rs");

    // 2. Sinh file du lieu RGBA cho icon cua so egui (tu PNG).
    let png_path = manifest_dir.join("..").join("assets").join("bie-studio-logo.png");
    let src_dir = manifest_dir.join("src");
    let icon_data_path = src_dir.join("generated_icon_data.rs");

    if png_path.exists() {
        let img = image::open(&png_path)
            .expect("khong the mo PNG logo")
            .into_rgba8();
        let (width, height) = img.dimensions();
        let rgba = img.into_raw();

        let content = format!(
            "//! Du lieu icon hoa mai tu dong sinh boi build.rs. Khong chinh sua tay.\npub const ICON_WIDTH: u32 = {};\npub const ICON_HEIGHT: u32 = {};\npub const ICON_RGBA: &[u8] = &[{}];\n",
            width,
            height,
            rgba.iter()
                .map(|b| b.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        std::fs::write(&icon_data_path, &content)
            .expect("khong the ghi generated_icon_data.rs");
        println!("cargo:rerun-if-changed=assets/bie-studio-logo.png");
    } else {
        eprintln!("CANH BAO: khong tim thay assets/bie-studio-logo.png, cua so GUI se khong co icon");
    }
}
