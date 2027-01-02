//! `bie-studio` — phân tích, đóng gói và xác thực tệp `.BIE`
//! (Binary Interface Executable) cho Easy OS — Chặng 10B.
//!
//! Chế độ GUI (mặc định, chạy không tham số):
//!   bie-studio
//!
//! Chế độ CLI:
//!   bie-studio inspect <input>
//!   bie-studio pack <input> -o <output.bie> [--caps vfs,ui,net]
//!   bie-studio validate <file.bie>

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod demo_e2e;
mod elf;
mod macho;
mod generated_icon_data;
mod gui;
mod icon;
mod model;
mod pack;
mod pe;
mod profile;

use std::{fs, path::Path, process};

use crate::profile::AppProfile;

/// Gắn console của quy trình cha vào bản CLI trên Windows (để đầu ra in ra
/// terminal gọi lệnh thay vì bị nuốt khi .exe không có cửa sổ console riêng).
#[cfg(target_os = "windows")]
fn attach_parent_console() {
    use std::os::raw::c_int;
    const ATTACH_PARENT_PROCESS: c_int = -1i32;
    extern "system" {
        fn AttachConsole(dwProcessId: c_int) -> c_int;
    }
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(target_os = "windows")]
    if args.len() > 1 {
        attach_parent_console();
    }
    if args.len() <= 1 {
        let mut native_options = eframe::NativeOptions::default();
        // Đặt icon cửa sổ GUI từ logo hoa mai Easy OS (tương tự icon .exe).
        native_options.viewport = egui::ViewportBuilder::default().with_icon(
            egui::IconData {
                width: generated_icon_data::ICON_WIDTH,
                height: generated_icon_data::ICON_HEIGHT,
                rgba: generated_icon_data::ICON_RGBA.to_vec(),
            },
        );
        let result = eframe::run_native(
            "bie-studio — Easy OS .BIE Toolchain",
            native_options,
            Box::new(|cc| {
                // Nhúng font tiếng Việt (JetBrains Mono, có dải Latin Extended
                // Additional U+1E00..U+1EFF) để bie-studio.exe portable, không phụ
                // thuộc font hệ thống.
                let font_data = include_bytes!("../../assets/JetBrainsMono-Regular.ttf");
                let mut font_defs = egui::FontDefinitions::default();
                font_defs.font_data.insert(
                    "vietnamese".to_owned(),
                    egui::FontData::from_static(font_data),
                );
                // Chèn font tiếng Việt lên đầu danh sách proportional (ưu tiên cao nhất).
                match font_defs
                    .families
                    .get_mut(&egui::FontFamily::Proportional)
                {
                    Some(families) => families.insert(0, "vietnamese".to_owned()),
                    None => {
                        font_defs.families.insert(
                            egui::FontFamily::Proportional,
                            vec!["vietnamese".to_owned()],
                        );
                    }
                }
                // Thêm vào monospace làm fallback cho khung nhật ký/bảng.
                match font_defs.families.get_mut(&egui::FontFamily::Monospace) {
                    Some(families) => families.push("vietnamese".to_owned()),
                    None => {
                        font_defs.families.insert(
                            egui::FontFamily::Monospace,
                            vec!["vietnamese".to_owned()],
                        );
                    }
                }
                // Giữ icon/emoji mặc định của egui làm fallback phía sau font tiếng Việt.
                cc.egui_ctx.set_fonts(font_defs);
                Ok(Box::new(gui::BieStudioGui::new()))
            }),
        );
        if let Err(e) = result {
            eprintln!("Lỗi khởi động GUI: {e}");
            process::exit(1);
        }
        return;
    }
    if let Err(e) = run(&args) {
        eprintln!("Lỗi: {}", e);
        process::exit(1);
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let mut rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    if rest.is_empty() || rest[0] == "--help" || rest[0] == "-h" {
        usage();
        return Ok(());
    }
    let command = rest.remove(0);
    match command {
        "inspect" => {
            ensure_args(&rest, 1, "inspect")?;
            let bytes = fs::read(rest[0])
                .map_err(|e| format!("không đọc được '{}': {}", rest[0], e))?;
            let exe = model::parse_exe(&bytes)?;
            print!("{}", pack::inspect_report(&exe));
            Ok(())
        }
        "pack" => {
            let opts = parse_pack_opts(&rest)?;
            let bytes = fs::read(opts.input)
                .map_err(|e| format!("không đọc được '{}': {}", opts.input, e))?;
            let exe = model::parse_exe(&bytes)?;
            let mut caps = opts.caps;
            // Nếu có hồ sơ và không chỉ định --caps, tự lấy recommended_cap_mask()
            // từ hồ sơ (dựa trên các API đã quan sát qua trace).
            let profile = match opts.profile {
                Some(path) => Some(
                    AppProfile::load_from_file(Path::new(path)).map_err(|e| {
                        format!("không tải hồ sơ '{path}': {e}")
                    })?,
                ),
                None => None,
            };
            if profile.is_some() && !opts.caps_given {
                caps = profile.as_ref().unwrap().recommended_cap_mask();
                println!(
                    "Lấy cap_mask từ hồ sơ: 0x{:08X} (VFS={}, UI={}, Net={})",
                    caps,
                    caps & bie_format::cap_mask::VFS != 0,
                    caps & bie_format::cap_mask::UI != 0,
                    caps & bie_format::cap_mask::NET != 0
                );
            }
            let (mut bie, fallbacks) = if opts.adaptive {
                pack::build_bie_adaptive(&exe, caps)?
            } else {
                (pack::build_bie(&exe, caps)?, Vec::new())
            };
            // Ký Ed25519 nếu người dùng chọn khóa bí mật (--sign <file.key>).
            if let Some(key_path) = opts.sign {
                let sk_bytes = fs::read(key_path).map_err(|e| {
                    format!("không đọc khóa bí mật '{key_path}': {e}")
                })?;
                let sk: [u8; 32] =
                    <[u8; 32]>::try_from(sk_bytes).map_err(|_| "khóa bí mật phải có đúng 32 byte".to_string())?;
                pack::sign_bie(&mut bie, &sk).map_err(|e| format!("ký Ed25519 thất bại: {e}"))?;
                println!("Đã ký Ed25519 (tự xác thực OK)");
            }
            // Nếu không chỉ định -o, tự động đặt tên tệp xuất là <tên_nguồn>.bie
            let output_path = opts.output.unwrap_or_else(|| {
                Path::new(opts.input)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|stem| format!("{stem}.bie"))
                    .unwrap_or_else(|| "output.bie".to_string())
            });
            fs::write(&output_path, &bie).map_err(|e| format!("không ghi '{output_path}': {e}"))?;
            let file = fs::read(&output_path).map_err(|e| format!("không đọc lại '{output_path}': {e}"))?;
            let p =
                bie_format::parse_bie(&file).map_err(|e| format!("tự xác thực thất bại: {:?}", e))?;
            println!(
                "Đã đóng gói '{}' -> '{}' ({} byte)",
                opts.input,
                output_path,
                bie.len()
            );
            println!(
                "Kiến trúc: {} | entry: 0x{:016X} | base: 0x{:016X} | image: {} | sections: {} | imports: {} | relocs: {} | cap_mask: 0x{:08X}",
                p.header.arch,
                p.header.entry_vaddr,
                p.header.preferred_base,
                p.header.image_size,
                p.section_count,
                p.import_count,
                p.reloc_count,
                p.header.cap_mask
            );
            // Thông tin icon nếu có
            if let Some((w, h, _)) = bie_format::extract_icon_rgba(&bie) {
                println!("Icon: {w}x{h} RGBA (đã nhúng vào tệp .BIE)");
            }
            println!("Tự xác thực qua bie_format::parse_bie(): OK");
            if opts.adaptive && !fallbacks.is_empty() {
                println!(
                    "CẢNH BÁO: {} hàm nhập chưa có ánh xạ ABI đã được gán Adaptive Fallback (service=0x00FF, fn_id tăng dần):",
                    fallbacks.len()
                );
                for f in &fallbacks {
                    println!("  - {f}");
                }
                println!(
                    "Các hàm này nhận E_UNSUPPORTED sạch tại runtime (không crash) và được ghi vào Nhật ký hệ thống Easy OS (dạng [BIE-FALLBACK]) để học bổ sung trong bie-studio."
                );
            }
            Ok(())
        }
        "demo-e2e" => {
            let opts = parse_demo_e2e_opts(&rest)?;
            demo_e2e::run(opts.output, opts.key)
        }
        "validate" => {
            ensure_args(&rest, 1, "validate")?;
            let file = fs::read(rest[0])
                .map_err(|e| format!("không đọc được '{}': {}", rest[0], e))?;
            let p = bie_format::parse_bie(&file)
                .map_err(|e| format!(".BIE không hợp lệ: {:?}", e))?;
            print!("{}", pack::validate_summary(&p, &file)?);
            // --pubkey <file.pub> tùy chọn: xác thực chữ ký Ed25519 của tệp .BIE.
            let mut pubkey_path: Option<&str> = None;
            let mut i = 1;
            while i < rest.len() {
                match rest[i] {
                    "--pubkey" => {
                        pubkey_path = Some(rest.get(i + 1).ok_or("--pubkey cần <file.pub>")?);
                        i += 2;
                    }
                    s => return Err(format!("tùy chọn không xác định của 'validate': '{s}'")),
                }
            }
            if let Some(path) = pubkey_path {
                let pk_bytes =
                    fs::read(path).map_err(|e| format!("không đọc '{path}': {e}"))?;
                let pk: [u8; 32] =
                    <[u8; 32]>::try_from(pk_bytes).map_err(|_| "khóa công khai phải có đúng 32 byte".to_string())?;
                match bie_format::ed25519::verify_bie(&file, &pk) {
                    Ok(()) => println!("Ed25519: HỢP LỆ"),
                    Err(e) => return Err(format!("Ed25519: KHÔNG HỢP LỆ ({:?})", e)),
                }
            }
            Ok(())
        }
        "keygen" => {
            // Sinh cặp khóa Ed25519: <prefix>.key (bí mật 32 byte) + <prefix>.pub (công khai 32 byte).
            let mut prefix: Option<&str> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "-o" => {
                        prefix = Some(rest.get(i + 1).ok_or("-o cần <prefix>")?);
                        i += 2;
                    }
                    s => return Err(format!("tùy chọn không xác định của 'keygen': '{s}'")),
                }
            }
            let prefix = prefix.ok_or("keygen cần -o <prefix>")?;
            let mut sk = [0u8; 32];
            fill_random(&mut sk)?;
            let pk = bie_format::ed25519::secret_to_public(&sk);
            fs::write(format!("{prefix}.key"), &sk)
                .map_err(|e| format!("không ghi '{prefix}.key': {e}"))?;
            fs::write(format!("{prefix}.pub"), &pk)
                .map_err(|e| format!("không ghi '{prefix}.pub': {e}"))?;
            println!("Đã sinh khóa Ed25519: '{prefix}.key' + '{prefix}.pub'");
            Ok(())
        }
        "profile" => {
            if rest.is_empty() {
                return Err("lệnh 'profile' cần sub-command: init / merge / status".into());
            }
            let sub = rest.remove(0);
            match sub {
                "init" => profile::init_command(&rest),
                "merge" => profile::merge_command(&rest),
                "status" => profile::status_command(&rest),
                other => Err(format!(
                    "sub-command không xác định của 'profile': '{other}' (init / merge / status)"
                )),
            }
        }
        _ => Err(format!(
            "lệnh không xác định: '{command}' (dùng inspect / pack / validate / keygen / demo-e2e / profile)"
        )),
    }
}

fn usage() {
    println!(
        "bie-studio CLI (Easy OS .BIE toolchain) — Chặng 10B
Usage:
  bie-studio inspect <input>
  bie-studio pack <input> -o <output.bie> [--caps vfs,ui,net] [--profile <profile.json>] [--adaptive] [--sign <file.key>]
  bie-studio validate <file.bie> [--pubkey <file.pub>]
  bie-studio keygen -o <prefix>
  bie-studio demo-e2e -o <output.bie> [--key <privkey.bin>]
  bie-studio profile init <input> -o <profile.json>
  bie-studio profile merge <profile.json> [--api <dll!fn>]... [--resource <item>]... [--trace <file.txt>]
  bie-studio profile status <profile.json>
"
    );
}

/// Tùy chọn của lệnh `pack`.
struct PackOpts<'a> {
    input: &'a str,
    output: Option<String>,
    caps: u32,
    /// Đã chỉ định `--caps` một cách rõ ràng hay chưa (để biết có nên lấy
    /// `recommended_cap_mask()` từ hồ sơ khi không).
    caps_given: bool,
    /// Đường dẫn hồ sơ `.bie-profile.json` nếu có.
    profile: Option<&'a str>,
    /// Dùng `build_bie_adaptive` (cho phép đóng gói thử khi còn API thiếu).
    adaptive: bool,
    /// Đường dẫn tệp khóa bí mật Ed25519 (32 byte) nếu yêu cầu ký sau khi đóng gói.
    sign: Option<&'a str>,
}

fn parse_pack_opts<'a>(rest: &'a [&'a str]) -> Result<PackOpts<'a>, String> {
    let mut input = None;
    let mut output: Option<String> = None;
    let mut caps: u32 = 0;
    let mut caps_given = false;
    let mut profile: Option<&'a str> = None;
    let mut adaptive = false;
    let mut sign: Option<&'a str> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "-o" => {
                output = Some(rest.get(i + 1).ok_or("-o cần <output.bie>")?.to_string());
                i += 2;
            }
            "--caps" => {
                caps = parse_caps(rest.get(i + 1).ok_or("--caps cần <danh sách>")?)?;
                caps_given = true;
                i += 2;
            }
            s if s.starts_with("--caps=") => {
                caps = parse_caps(&s[7..])?;
                caps_given = true;
                i += 1;
            }
            "--profile" => {
                profile = Some(rest.get(i + 1).ok_or("--profile cần <profile.json>")?);
                i += 2;
            }
            s if s.starts_with("--profile=") => {
                profile = Some(&s[10..]);
                i += 1;
            }
            "--adaptive" => {
                adaptive = true;
                i += 1;
            }
            "--sign" => {
                sign = Some(rest.get(i + 1).ok_or("--sign cần <file.key>")?);
                i += 2;
            }
            s => {
                input = Some(s);
                i += 1;
            }
        }
    }
    let input = input.ok_or("pack cần <input>")?;
    Ok(PackOpts {
        input,
        output,
        caps,
        caps_given,
        profile,
        adaptive,
        sign,
    })
}

fn parse_caps(list: &str) -> Result<u32, String> {
    let mut caps: u32 = 0;
    for part in list.split(',') {
        match part.trim() {
            "vfs" => caps |= bie_format::cap_mask::VFS,
            "ui" => caps |= bie_format::cap_mask::UI,
            "net" => caps |= bie_format::cap_mask::NET,
            "" => {}
            other => return Err(format!("cap_mask không xác định: '{other}' (vfs, ui, net)")),
        }
    }
    Ok(caps)
}

fn ensure_args(rest: &[&str], n: usize, cmd: &str) -> Result<(), String> {
    if rest.len() < n {
        return Err(format!("lệnh '{cmd}' cần {} đối số", n));
    }
    Ok(())
}

/// Tùy chọn của lệnh `demo-e2e`.
struct DemoE2eOpts<'a> {
    output: &'a str,
    key: Option<&'a str>,
}

fn parse_demo_e2e_opts<'a>(rest: &'a [&'a str]) -> Result<DemoE2eOpts<'a>, String> {
    let mut output: Option<&'a str> = None;
    let mut key: Option<&'a str> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "-o" => {
                output = Some(rest.get(i + 1).ok_or("-o cần <output.bie>")?);
                i += 2;
            }
            "--key" => {
                key = Some(rest.get(i + 1).ok_or("--key cần <file.key>")?);
                i += 2;
            }
            s => return Err(format!("tùy chọn không xác định của 'demo-e2e': '{s}'")),
        }
    }
    let output = output.ok_or("demo-e2e cần -o <output.bie>")?;
    Ok(DemoE2eOpts { output, key })
}

/// Điền `buf` bằng byte ngẫu nhiên từ hệ thống để sinh khóa bí mật Ed25519.
/// Trên Windows dùng `CryptGenRandom` (advapi32); trên Unix đọc `/dev/urandom`.
fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::raw::c_void;
        const PROV_RSA_FULL: u32 = 1;
        const CRYPT_VERIFYCONTEXT: u32 = 0xF0000000;
        extern "system" {
            fn CryptAcquireContextW(
                ph_prov: *mut *mut c_void,
                psz_container: *const u16,
                psz_provider: *const u16,
                dw_prov_type: u32,
                dw_flags: u32,
            ) -> i32;
            fn CryptGenRandom(h_prov: *mut c_void, dw_len: u32, pb_buffer: *mut u8) -> i32;
            fn CryptReleaseContext(h_prov: *mut c_void, dw_flags: u32) -> bool;
        }
        let mut prov: *mut c_void = std::ptr::null_mut();
        let acquired = unsafe {
            CryptAcquireContextW(
                &mut prov,
                std::ptr::null(),
                std::ptr::null(),
                PROV_RSA_FULL,
                CRYPT_VERIFYCONTEXT,
            )
        };
        if acquired == 0 {
            return Err("không mở supplied ngữ cảnh mã hóa Windows".into());
        }
        let ok = unsafe { CryptGenRandom(prov, buf.len() as u32, buf.as_mut_ptr()) };
        let released = unsafe { CryptReleaseContext(prov, 0) };
        let _ = released;
        if ok == 0 {
            return Err("CryptGenRandom thất bại".into());
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom")
            .map_err(|e| format!("không mở /dev/urandom: {e}"))?;
        f.read_exact(buf)
            .map_err(|e| format!("không đọc đủ entropy từ /dev/urandom: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bie_format::{self, reloc, Sha256};

    fn pack_and_check(label: &str, bytes: &[u8], caps: u32) -> Vec<u8> {
        let exe = model::parse_exe(bytes).unwrap_or_else(|e| {
            panic!("{label}: phân tích nguồn thất bại: {e}")
        });
        let bie = pack::build_bie(&exe, caps).unwrap_or_else(|e| {
            panic!("{label}: đóng gói thất bại: {e}")
        });
        let parsed = bie_format::parse_bie(&bie).unwrap_or_else(|e| {
            panic!("{label}: tự xác thực parse_bie thất bại: {:?}", e)
        });
        assert_eq!(
            parsed.section_count,
            exe.sections.len(),
            "{label}: số section không khớp"
        );
        assert_eq!(
            parsed.import_count,
            exe.imports.len(),
            "{label}: số import không khớp"
        );
        assert_eq!(
            parsed.reloc_count,
            exe.relocs.len(),
            "{label}: số reloc không khớp"
        );
        // Mã băm payload_sha256 trong header phải khớp hash tính lại từ payload các section.
        let mut hasher = Sha256::new();
        for i in 0..parsed.section_count {
            let sec = parsed.section_at(&bie, i).unwrap();
            let range = sec.file_offset as usize
                ..sec.file_offset as usize + sec.file_size as usize;
            hasher.update(&bie[range]);
        }
        assert_eq!(
            hasher.finalize().as_slice(),
            &bie[64..96],
            "{label}: sai payload_sha256"
        );
        bie
    }

    // PE32, base 0x400000, 1 section .text (R|X) tại RVA 0x1000, entry 0x401000.
    fn make_pe32() -> Vec<u8> {
        let code: [u8; 7] = [0xB8, 0x01, 0, 0, 0, 0xCD, 0x80]; // mov eax,1; int 0x80
        let mut f = vec![0u8; 0x400];
        f[0..2].copy_from_slice(b"MZ");
        f[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes()); // e_lfanew
        f[0x80..0x84].copy_from_slice(b"PE\0\0");
        f[0x84..0x86].copy_from_slice(&0x014cu16.to_le_bytes());     // Machine I386
        f[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());          // NumberOfSections
        f[0x94..0x96].copy_from_slice(&0xE0u16.to_le_bytes());       // SizeOfOptionalHeader
        f[0x96..0x98].copy_from_slice(&0x0102u16.to_le_bytes());     // Characteristics
        f[0x98..0x9a].copy_from_slice(&0x010bu16.to_le_bytes());     // Magic PE32
        f[0xa8..0xac].copy_from_slice(&0x1000u32.to_le_bytes());     // AddressOfEntryPoint
        f[0xb4..0xb8].copy_from_slice(&0x00400000u32.to_le_bytes()); // ImageBase
        f[0xb8..0xbc].copy_from_slice(&0x1000u32.to_le_bytes());     // SectionAlignment
        f[0xbc..0xc0].copy_from_slice(&0x200u32.to_le_bytes());      // FileAlignment
        f[0xd4..0xd8].copy_from_slice(&0x2000u32.to_le_bytes());     // SizeOfImage
        f[0xf4..0xf8].copy_from_slice(&16u32.to_le_bytes());         // NumberOfRvaAndSizes
        f[0x178..0x17d].copy_from_slice(b".text");
        f[0x180..0x184].copy_from_slice(&0x1000u32.to_le_bytes());   // VirtualSize
        f[0x184..0x188].copy_from_slice(&0x1000u32.to_le_bytes());   // VirtualAddress
        f[0x188..0x18c].copy_from_slice(&0x200u32.to_le_bytes());    // SizeOfRawData
        f[0x18c..0x190].copy_from_slice(&0x200u32.to_le_bytes());    // PointerToRawData
        f[0x19c..0x1a0].copy_from_slice(&0x60000020u32.to_le_bytes());// Characteristics R|X|CODE
        f[0x200..0x200 + code.len()].copy_from_slice(&code);
        f.resize(0x200 + 0x200, 0);
        f
    }

    // PE32+, base 0x140000000, 1 import (KERNEL32!ExitProcess) + 1 DIR64 reloc.
    fn make_pe32_with_import() -> Vec<u8> {
        let code: [u8; 10] = [0x48, 0xC7, 0xC0, 0x3C, 0, 0, 0, 0, 0x0F, 0x05]; // mov rax,60; syscall
        let mut f = vec![0u8; 0x1410];
        f[0..2].copy_from_slice(b"MZ");
        f[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes()); // e_lfanew
        f[0x80..0x84].copy_from_slice(b"PE\0\0");
        f[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes()); // Machine AMD64
        f[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());      // NumberOfSections
        f[0x94..0x96].copy_from_slice(&0xF0u16.to_le_bytes());   // SizeOfOptionalHeader
        f[0x96..0x98].copy_from_slice(&0x0102u16.to_le_bytes()); // Characteristics
        f[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());  // Magic PE32+
        f[0xa8..0xac].copy_from_slice(&0x1000u32.to_le_bytes()); // AddressOfEntryPoint
        f[0xb0..0xb8].copy_from_slice(&0x140000000u64.to_le_bytes()); // ImageBase
        f[0xc0..0xc4].copy_from_slice(&0x1000u32.to_le_bytes()); // SectionAlignment
        f[0xc4..0xc8].copy_from_slice(&0x200u32.to_le_bytes()); // FileAlignment
        f[0xd0..0xd8].copy_from_slice(&0x5000u64.to_le_bytes()); // SizeOfImage
        f[0x104..0x108].copy_from_slice(&16u32.to_le_bytes());  // NumberOfRvaAndSizes
        // Import directory RVA=0x1100 size=20 (dir[1] at 0x110)
        f[0x110..0x114].copy_from_slice(&0x1100u32.to_le_bytes());
        f[0x114..0x118].copy_from_slice(&20u32.to_le_bytes());
        // Base reloc directory RVA=0x2000 size=10 (dir[5] at 0x130)
        f[0x130..0x134].copy_from_slice(&0x2000u32.to_le_bytes());
        f[0x134..0x138].copy_from_slice(&10u32.to_le_bytes());
        // Section table at 0x188
        f[0x188..0x18d].copy_from_slice(b".text");
        f[0x190..0x194].copy_from_slice(&0x1600u32.to_le_bytes());  // VirtualSize
        f[0x194..0x198].copy_from_slice(&0x1000u32.to_le_bytes());  // VirtualAddress
        f[0x198..0x19c].copy_from_slice(&0x1400u32.to_le_bytes());  // SizeOfRawData
        f[0x19c..0x1a0].copy_from_slice(&0x200u32.to_le_bytes());   // PointerToRawData
        f[0x1ac..0x1b0].copy_from_slice(&0x60000020u32.to_le_bytes());// Characteristics R|X|CODE
        // Raw data (file 0x200 = RVA 0x1000)
        f[0x200..0x200 + code.len()].copy_from_slice(&code);
        // Import descriptor tại RVA 0x1100 -> file 0x300
        f[0x300..0x304].copy_from_slice(&0x1300u32.to_le_bytes()); // OriginalFirstThunk
        f[0x30c..0x310].copy_from_slice(&0x1200u32.to_le_bytes()); // Name
        f[0x310..0x314].copy_from_slice(&0x1400u32.to_le_bytes()); // FirstThunk
        // Tên DLL "KERNEL32" tại RVA 0x1200 -> file 0x400
        f[0x400..0x40D].copy_from_slice(b"KERNEL32.DLL\0");
        // ILT tại RVA 0x1300 -> file 0x500: 1 hàm theo tên (RVA 0x1500), rồi kết thúc
        f[0x500..0x508].copy_from_slice(&0x1500u64.to_le_bytes());
        // Hint/Name tại RVA 0x1500 -> file 0x700
        f[0x702..0x70e].copy_from_slice(b"ExitProcess\0");
        // IAT tại RVA 0x1400 -> file 0x600 (8 byte, loader sẽ điền)
        // Base relocation block tại RVA 0x2000 -> file 0x1200
        f[0x1200..0x1204].copy_from_slice(&0x2000u32.to_le_bytes()); // PageRVA
        f[0x1204..0x1208].copy_from_slice(&10u32.to_le_bytes());    // BlockSize
        f[0x1208..0x120a].copy_from_slice(&0xA100u16.to_le_bytes()); // type=DIR64, offset=0x100 -> patch RVA 0x2100 (file 0x1300)
        f.resize(0x1600, 0);
        f
    }

    // PE32+ với bảng .reloc chứa block có padding (entry ty=0) — mô phỏng PE thực tế.
    #[test]
    fn pe_parse_reloc_with_padding() {
        let mut pe = make_pe32_with_import();
        // Tăng DataDirectory[5] (Base Reloc) size từ 10 -> 14
        pe[0x134..0x138].copy_from_slice(&14u32.to_le_bytes());
        // Sửa block reloc: BlockSize 10 -> 14 (thêm 2 entry padding ty=0)
        pe[0x1204..0x1208].copy_from_slice(&14u32.to_le_bytes());
        // Entry 1 (padding, ty=0) tại 0x120A
        pe[0x120A..0x120C].copy_from_slice(&0u16.to_le_bytes());
        // Entry 2 (padding, ty=0) tại 0x120C
        pe[0x120C..0x120E].copy_from_slice(&0u16.to_le_bytes());
        let exe = model::parse_exe(&pe).expect("pe32+ parse");
        assert_eq!(
            exe.relocs.len(),
            1,
            "chỉ có 1 reloc DIR64 hợp lệ, 2 padding phải bị bỏ qua"
        );
        assert_eq!(exe.relocs[0].offset, 0x2100);
        assert_eq!(exe.relocs[0].ty, reloc::ABS64);
    }

    // ELF64 ET_EXEC, base 0x400000, 1 segment R|X, entry 0x400000.
    fn make_elf64() -> Vec<u8> {
        let code: [u8; 10] = [0x48, 0xC7, 0xC0, 0x3C, 0, 0, 0, 0, 0x0F, 0x05]; // mov rax,60; syscall
        let mut f = vec![0u8; 0x100a];
        f[0..4].copy_from_slice(b"\x7fELF");
        f[4] = 2; // ELFCLASS64
        f[5] = 1; // ELFDATA2LSB
        f[6] = 1; // EV_CURRENT
        f[16..18].copy_from_slice(&2u16.to_le_bytes());        // ET_EXEC
        f[18..20].copy_from_slice(&0x3eu16.to_le_bytes());     // EM_X86_64
        f[20..24].copy_from_slice(&1u32.to_le_bytes());        // version
        f[24..32].copy_from_slice(&0x400000u64.to_le_bytes()); // entry
        f[32..40].copy_from_slice(&64u64.to_le_bytes());       // phoff
        f[52..54].copy_from_slice(&64u16.to_le_bytes());       // ehsize
        f[54..56].copy_from_slice(&56u16.to_le_bytes());       // phentsize
        f[56..58].copy_from_slice(&1u16.to_le_bytes());        // phnum
        f[64..68].copy_from_slice(&1u32.to_le_bytes());        // PT_LOAD
        f[68..72].copy_from_slice(&5u32.to_le_bytes());        // R|X
        f[72..80].copy_from_slice(&0x1000u64.to_le_bytes());   // offset
        f[80..88].copy_from_slice(&0x400000u64.to_le_bytes()); // vaddr
        f[96..104].copy_from_slice(&(code.len() as u64).to_le_bytes()); // filesz
        f[104..112].copy_from_slice(&0x1000u64.to_le_bytes()); // memsz
        f[112..120].copy_from_slice(&0x1000u64.to_le_bytes()); // align
        f[0x1000..0x1000 + code.len()].copy_from_slice(&code);
        f
    }

    #[test]
    fn pack_pe32_ok() {
        let bie = pack_and_check("pe32", &make_pe32(), 0);
        assert_eq!(bie[8..12], 1u32.to_le_bytes()); // arch x86_32
        assert_eq!(bie[16..20], 0u32.to_le_bytes()); // cap_mask = 0
    }

    #[test]
    fn pack_pe32_with_import_ok() {
        let bie = pack_and_check("pe32+", &make_pe32_with_import(), 0);
        assert_eq!(bie[8..12], 2u32.to_le_bytes()); // arch x86_64
        assert_eq!(bie[48..52], 1u32.to_le_bytes()); // import_count = 1
        assert_eq!(bie[52..56], 1u32.to_le_bytes()); // reloc_count = 1
        let parsed = bie_format::parse_bie(&bie).unwrap();
        let imp = parsed.import_at(&bie, 0).unwrap();
        // kernel32.dll!ExitProcess -> easy.sys (service_id=1), sys::EXIT (fn_id=1) theo kernel/src/bie_abi.rs
        assert_eq!(imp.service_id, 1);
        assert_eq!(imp.fn_id, 1);
        assert_eq!(imp.patch_vaddr, 0x140001400);
        let rel = parsed.reloc_at(&bie, 0).unwrap();
        assert_eq!(rel.offset, 0x2100);
        assert_eq!(rel.ty, reloc::ABS64);
    }

    #[test]
    fn pack_reject_unmapped_import() {
        let mut pe = make_pe32_with_import();
        // Đổi tên hàm nhập thành hàm không có ánh xạ trong resolve_abi().
        pe[0x702..0x702 + 9].copy_from_slice(b"NopeFunc\0");
        pe[0x70B..0x70E].fill(0);
        let exe = model::parse_exe(&pe).expect("pe32+ parse");
        assert_eq!(exe.imports.len(), 1);
        let err = pack::build_bie(&exe, 0).unwrap_err();
        assert!(
            err.contains("chưa có ánh xạ"),
            "lỗi phải liệt kê hàm chưa ánh xạ, nhận: {err}"
        );
        assert!(
            err.contains("KERNEL32.DLL!NopeFunc"),
            "lỗi phải ghi tên hàm chưa ánh xạ, nhận: {err}"
        );
    }

    #[test]
    fn pack_adaptive_gans_fallback_cho_import_chua_anh_xa() {
        let mut pe = make_pe32_with_import();
        // Đổi tên hàm nhập thành hàm không có ánh xạ trong resolve_abi().
        pe[0x702..0x702 + 9].copy_from_slice(b"NopeFunc\0");
        pe[0x70B..0x70E].fill(0);
        let exe = model::parse_exe(&pe).expect("pe32+ parse");
        assert_eq!(exe.imports.len(), 1);

        // Chế độ mặc định (không adaptive) phải từ chối.
        let err = pack::build_bie(&exe, 0).unwrap_err();
        assert!(
            err.contains("chưa có ánh xạ"),
            "lỗi phải liệt kê hàm chưa ánh xạ, nhận: {err}"
        );

        // Chế độ Adaptive gán service_id = 0x00FF, fn_id = 1 và trả về danh sách fallback.
        let (bie, fallbacks) = pack::build_bie_adaptive(&exe, 0).unwrap();
        assert_eq!(fallbacks, vec!["KERNEL32.DLL!NopeFunc"]);
        let parsed = bie_format::parse_bie(&bie).unwrap();
        assert_eq!(parsed.import_count, 1);
        let imp = parsed.import_at(&bie, 0).unwrap();
        assert_eq!(imp.service_id, 0x00FF);
        assert_eq!(imp.fn_id, 1);
        assert_eq!(imp.patch_vaddr, 0x140001400);
    }

    #[test]
    fn pack_elf64_ok() {
        let bie = pack_and_check("elf64", &make_elf64(), bie_format::cap_mask::VFS);
        assert_eq!(bie[8..12], 2u32.to_le_bytes()); // arch x86_64
        assert_eq!(bie[16..20], 1u32.to_le_bytes()); // cap_mask = VFS
    }

    #[test]
    fn pack_reject_wx_section() {
        let mut pe = make_pe32();
        pe[0x19c..0x1a0].copy_from_slice(&0xE0000020u32.to_le_bytes()); // R|W|X
        let exe = model::parse_exe(&pe).expect("pe32 parse");
        let err = pack::build_bie(&exe, 0).unwrap_err();
        assert!(err.contains("W^X"), "unexpected error: {err}");
    }

    #[test]
    fn pack_reject_unaligned_vaddr() {
        let mut pe = make_pe32();
        pe[0x184..0x188].copy_from_slice(&0x1001u32.to_le_bytes()); // VirtualAddress không căn
        let exe = model::parse_exe(&pe).unwrap();
        let err = pack::build_bie(&exe, 0).unwrap_err();
        assert!(err.contains("không căn 4 KiB"), "unexpected: {err}");
    }

    #[test]
    fn validate_garbage_rejected() {
        assert!(bie_format::parse_bie(b"not a bie file").is_err());
        let mut hdr = vec![0u8; 160];
        hdr[0..4].copy_from_slice(b"BIE\0");
        hdr[4..8].copy_from_slice(&2u32.to_le_bytes()); // version không hỗ trợ
        assert_eq!(
            bie_format::parse_bie(&hdr),
            Err(bie_format::BieError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn elf_parse_reloc() {
        // ELF64 với 1 mục .rela.text: R_X86_64_64 tại r_offset = 0x400008.
        let mut f = vec![0u8; 0x2000];
        f[0..4].copy_from_slice(b"\x7fELF");
        f[4] = 2;
        f[5] = 1;
        f[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        f[18..20].copy_from_slice(&0x3eu16.to_le_bytes()); // EM_X86_64
        f[24..32].copy_from_slice(&0x400000u64.to_le_bytes()); // entry
        f[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
        f[40..48].copy_from_slice(&0x200u64.to_le_bytes()); // shoff
        f[52..54].copy_from_slice(&64u16.to_le_bytes()); // ehsize
        f[54..56].copy_from_slice(&56u16.to_le_bytes()); // phentsize
        f[56..58].copy_from_slice(&1u16.to_le_bytes()); // phnum
        f[58..60].copy_from_slice(&64u16.to_le_bytes()); // shentsize
        f[60..62].copy_from_slice(&4u16.to_le_bytes()); // shnum
        f[62..64].copy_from_slice(&3u16.to_le_bytes()); // shstrndx
        // 1 segment PT_LOAD tại 64..120
        f[64..68].copy_from_slice(&1u32.to_le_bytes());
        f[68..72].copy_from_slice(&5u32.to_le_bytes());
        f[72..80].copy_from_slice(&0x1000u64.to_le_bytes());
        f[80..88].copy_from_slice(&0x400000u64.to_le_bytes());
        f[96..104].copy_from_slice(&0x1000u64.to_le_bytes());
        f[104..112].copy_from_slice(&0x1000u64.to_le_bytes());
        f[112..120].copy_from_slice(&0x1000u64.to_le_bytes());
        // 4 section header tại 0x200
        f[0x244..0x248].copy_from_slice(&1u32.to_le_bytes()); // sh[1] .text type=SHT_PROGBITS
        f[0x248..0x250].copy_from_slice(&4u64.to_le_bytes()); // SHF_EXECINSTR
        f[0x250..0x258].copy_from_slice(&0x400000u64.to_le_bytes());
        f[0x258..0x260].copy_from_slice(&0x1000u64.to_le_bytes());
        f[0x260..0x268].copy_from_slice(&10u64.to_le_bytes());
        f[0x270..0x278].copy_from_slice(&16u64.to_le_bytes());
        f[0x284..0x288].copy_from_slice(&4u32.to_le_bytes()); // sh[2] .rela.text sh_type = SHT_RELA
        f[0x298..0x2a0].copy_from_slice(&0x400u64.to_le_bytes()); // sh_offset = 0x400
        f[0x2a0..0x2a8].copy_from_slice(&24u64.to_le_bytes()); // sh_size = 24
        f[0x2ac..0x2b0].copy_from_slice(&1u32.to_le_bytes()); // sh_info = 1 (.text)
        f[0x2b0..0x2b8].copy_from_slice(&8u64.to_le_bytes()); // sh_addralign = 8
        f[0x2b8..0x2c0].copy_from_slice(&24u64.to_le_bytes()); // sh_entsize = 24
        f[0x304..0x308].copy_from_slice(&3u32.to_le_bytes()); // sh[3] .shstrtab type=SHT_STRTAB
        f[0x318..0x320].copy_from_slice(&0x380u64.to_le_bytes()); // sh_offset
        f[0x320..0x328].copy_from_slice(&28u64.to_le_bytes()); // sh_size
        // shstrtab: "\0.text\0.rela.text\0.shstrtab\0" (.text=1, .rela.text=7, .shstrtab=18)
        f[0x380..0x380 + 28].copy_from_slice(
            b"\0.text\0.rela.text\0.shstrtab\0",
        );
        // .rela.text tại 0x400: 1 mục Rela
        f[0x400..0x408].copy_from_slice(&0x400008u64.to_le_bytes()); // r_offset
        f[0x408..0x410]
            .copy_from_slice(&((1u64 << 32) | 1).to_le_bytes()); // r_info: sym=1, type=R_X86_64_64
        let exe = elf::parse(&f).unwrap();
        assert_eq!(exe.relocs.len(), 1);
        assert_eq!(exe.relocs[0].offset, 8);
        assert_eq!(exe.relocs[0].ty, reloc::ABS64);
    }

    #[test]
    fn elf_parse_imports() {
        // ELF64 với 1 biểu tượng chưa định nghĩa "ExitProcess" trong .symtab.
        let mut f = vec![0u8; 0x518];
        f[0..4].copy_from_slice(b"\x7fELF");
        f[4] = 2;
        f[5] = 1;
        f[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        f[18..20].copy_from_slice(&0x3eu16.to_le_bytes()); // EM_X86_64
        f[24..32].copy_from_slice(&0x400000u64.to_le_bytes()); // entry
        f[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
        f[40..48].copy_from_slice(&0x200u64.to_le_bytes()); // shoff
        f[52..54].copy_from_slice(&64u16.to_le_bytes()); // ehsize
        f[54..56].copy_from_slice(&56u16.to_le_bytes()); // phentsize
        f[56..58].copy_from_slice(&1u16.to_le_bytes()); // phnum
        f[58..60].copy_from_slice(&64u16.to_le_bytes()); // shentsize
        f[60..62].copy_from_slice(&4u16.to_le_bytes()); // shnum
        f[62..64].copy_from_slice(&3u16.to_le_bytes()); // shstrndx
        f[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        f[68..72].copy_from_slice(&5u32.to_le_bytes());
        f[72..80].copy_from_slice(&0x100u64.to_le_bytes());
        f[80..88].copy_from_slice(&0x400000u64.to_le_bytes());
        f[96..104].copy_from_slice(&10u64.to_le_bytes());
        f[104..112].copy_from_slice(&0x1000u64.to_le_bytes());
        f[112..120].copy_from_slice(&0x1000u64.to_le_bytes());
        // sh[1] .symtab tại 0x240: type=2, link=2, offset=0x300, size=24, entsize=24, addralign=8
        f[0x240..0x244].copy_from_slice(&1u32.to_le_bytes());
        f[0x244..0x248].copy_from_slice(&2u32.to_le_bytes());
        f[0x258..0x260].copy_from_slice(&0x300u64.to_le_bytes());
        f[0x260..0x268].copy_from_slice(&24u64.to_le_bytes());
        f[0x268..0x26c].copy_from_slice(&2u32.to_le_bytes()); // sh_link -> .strtab
        f[0x270..0x278].copy_from_slice(&8u64.to_le_bytes());
        // sh[2] .strtab tại 0x2a0: type=3, offset=0x380
        f[0x298..0x2a0].copy_from_slice(&0x380u64.to_le_bytes()); // sh[2] .strtab sh_offset = 0x380
        // sh[3] .shstrtab tại 0x300: type=3, offset=0x400
        f[0x304..0x308].copy_from_slice(&3u32.to_le_bytes());
        f[0x318..0x320].copy_from_slice(&0x400u64.to_le_bytes());
        f[0x330..0x338].copy_from_slice(&1u64.to_le_bytes());
        // shstrtab: "\0.symtab\0.strtab\0.shstrtab\0" (.symtab=1, .strtab=9, .shstrtab=17)
        f[0x400..0x400 + 27].copy_from_slice(
            b"\0.symtab\0.strtab\0.shstrtab\0",
        );
        // strtab của symtab tại 0x380: "\0ExitProcess\0"
        f[0x381..0x381 + 12].copy_from_slice(b"ExitProcess\0");
        // biểu tượng tại 0x300: st_name=1, st_info=0x10 (GLOBAL), st_shndx=0 (UND)
        f[0x300..0x304].copy_from_slice(&1u32.to_le_bytes());
        f[0x310] = 0x10; // st_info: GLOBAL (binding=1, type=0)
        f[0x312..0x314].copy_from_slice(&0u16.to_le_bytes()); // st_shndx = SHN_UNDEF
        let exe = elf::parse(&f).unwrap();
        assert_eq!(exe.imports.len(), 1);
        assert_eq!(exe.imports[0].dll, "");
        assert_eq!(exe.imports[0].name, "ExitProcess");
        assert_eq!(exe.imports[0].patch_vaddr, 0);
        assert_eq!(exe.imports[0].call_conv, bie_format::call_conv::SYSV64);
    }

    #[test]
    fn inspect_pe32_report() {
        let exe = model::parse_exe(&make_pe32()).unwrap();
        let report = pack::inspect_report(&exe);
        assert!(report.contains("PE32"));
        assert!(report.contains("x86_32"));
        assert!(report.contains(".text"));
        assert!(report.contains("SẴN SÀNG đóng gói .BIE"));
        assert!(!report.contains("⚠ W^X"));
    }

    #[test]
    fn inspect_pe32_with_import_report() {
        let exe = model::parse_exe(&make_pe32_with_import()).unwrap();
        let report = pack::inspect_report(&exe);
        assert!(report.contains("KERNEL32"));
        assert!(report.contains("ExitProcess"));
    }

    #[test]
    fn pack_sign_and_verify_roundtrip() {
        let exe = model::parse_exe(&make_pe32()).unwrap();
        let mut bie = pack::build_bie(&exe, 0).unwrap();
        let sk: [u8; 32] = [0x42; 32];
        let pk = bie_format::ed25519::secret_to_public(&sk);
        pack::sign_bie(&mut bie, &sk).unwrap();
        // Xác thực chữ ký thành công.
        assert!(bie_format::ed25519::verify_bie(&bie, &pk).is_ok());
        // Sửa 1 byte trong vùng đã ký (cap_mask tại byte 16) -> chữ ký sai.
        let mut tampered = bie.clone();
        tampered[16] ^= 0x01;
        assert!(bie_format::ed25519::verify_bie(&tampered, &pk).is_err());
        // Sửa 1 byte payload section -> parse_bie lỗi Sha256Mismatch trước khi kiểm tra chữ ký.
        let mut tampered2 = bie.clone();
        let payload_offset =
            u64::from_le_bytes([bie[176], bie[177], bie[178], bie[179], bie[180], bie[181], bie[182], bie[183]])
                as usize;
        tampered2[payload_offset] ^= 0x01;
        assert!(bie_format::ed25519::verify_bie(&tampered2, &pk).is_err());
    }
}
