//! Tạo tệp `.BIE` kiểm thử end-to-end (E2E) cho Easy OS.
//!
//! Lệnh: `bie-studio demo-e2e -o <out.bie> [--key <privkey.bin>]`
//!
//! Sinh payload mã máy x86_64 gọi trực tiếp cổng Native ABI (`syscall`, RAX = 0xFFFF),
//! đóng gói thành `.BIE` v1 (`cap_mask = UI`), ký Ed25519 và ghi ra tệp.

use crate::model::{align_up, ExeFile, ExeSection};
use bie_format::{self, cap_mask, perms, BieArch};
use std::fs;

const PREFERRED_BASE: u64 = 0x0000_0000_4000_0000;
const TEXT_VADDR: u64 = PREFERRED_BASE;        // .text tại base
const RODATA_VADDR: u64 = PREFERRED_BASE + 0x1000; // .rodata tại trang kế tiếp
const PAGE_SIZE: u64 = 4096;

const LOG_STR_MSG: &str = "Easy OS BIE E2E OK";
const TOAST_MSG: &str = "BIE E2E: Chay thanh cong!";

/// Sinh (đã ký Ed25519) bytes tệp `.BIE` E2E, dùng khóa bí mật `sk`.
pub fn generate_demo_bie(sk: &[u8; 32]) -> Result<Vec<u8>, String> {
    // --- 1. Xây dựng dữ liệu .rodata ---
    let log_msg_bytes = LOG_STR_MSG.as_bytes();
    let toast_msg_bytes = TOAST_MSG.as_bytes();

    let mut rodata = vec![0u8; 0x70];
    // Chuỗi LOG_STR tại offset 0x00 ("Easy OS BIE E2E OK\0" = 20 byte)
    rodata[0..log_msg_bytes.len()].copy_from_slice(log_msg_bytes);
    // Chuỗi TOAST tại offset 0x14 ("BIE E2E: Chay thanh cong!\0" = 29 byte)
    rodata[0x14..0x14 + toast_msg_bytes.len()].copy_from_slice(toast_msg_bytes);

    // Struct đối số LOG_STR tại offset 0x40: (msg_ptr, msg_len)
    rodata[0x40..0x48].copy_from_slice(&RODATA_VADDR.to_le_bytes());                    // msg_ptr
    rodata[0x48..0x50].copy_from_slice(&(log_msg_bytes.len() as u64).to_le_bytes());   // msg_len = 19

    // Struct đối số TOAST tại offset 0x50: (msg_ptr, msg_len, duration_secs)
    rodata[0x50..0x58].copy_from_slice(&(RODATA_VADDR + 0x14).to_le_bytes());          // msg_ptr
    rodata[0x58..0x60].copy_from_slice(&(toast_msg_bytes.len() as u64).to_le_bytes()); // msg_len = 28
    rodata[0x60..0x68].copy_from_slice(&5u64.to_le_bytes());                            // duration_secs = 5

    // --- 2. Xây dựng mã máy .text (x86_64, syscall trực tiếp tới cổng ABI) ---
    let mut text = Vec::new();
    emit_syscall(&mut text, 1, 10, RODATA_VADDR + 0x40);   // easy.sys::LOG_STR(args = 0x40010040)
    emit_syscall(&mut text, 4, 2, RODATA_VADDR + 0x50);    // easy.ui::TOAST(args = 0x40010050)
    emit_syscall(&mut text, 1, 6, 100);                    // easy.sys::SLEEP(100ms)
    emit_syscall(&mut text, 1, 0x00FF, 0);                 // hàm chưa hỗ trợ (Adaptive Fallback)
    emit_syscall(&mut text, 1, 1, 0);                      // easy.sys::EXIT(0)
    text.push(0x0F); text.push(0x0B);                       // ud2 (an toàn nếu syscall quay về)

    // --- 3. Xây dựng ExeFile ---
    let image_end = RODATA_VADDR.checked_add(PAGE_SIZE).ok_or("tràn số image_end")?;
    let image_size = align_up(image_end - PREFERRED_BASE, PAGE_SIZE);

    let exe = ExeFile {
        format: crate::model::ExeFormat::Elf64,
        arch: BieArch::X86_64,
        entry_vaddr: TEXT_VADDR,
        preferred_base: PREFERRED_BASE,
        image_size,
        sections: vec![
            ExeSection {
                name: ".text".into(),
                vaddr: TEXT_VADDR,
                vsize: PAGE_SIZE,
                file_offset: 0,
                file_size: text.len() as u64,
                perms: perms::READ | perms::EXEC,
                data: text,
            },
            ExeSection {
                name: ".rodata".into(),
                vaddr: RODATA_VADDR,
                vsize: PAGE_SIZE,
                file_offset: 0,
                file_size: rodata.len() as u64,
                perms: perms::READ,
                data: rodata,
            },
        ],
        imports: Vec::new(),
        relocs: Vec::new(),
        is_dotnet: false,
        icon_rgba: None,
    };

    // --- 4. Đóng gói .BIE (cap_mask = UI) ---
    let mut bie = crate::pack::build_bie(&exe, cap_mask::UI)
        .map_err(|e| format!("đóng gói .BIE thất bại: {e}"))?;

    // --- 5. Ký Ed25519 ---
    crate::pack::sign_bie(&mut bie, sk).map_err(|e| format!("ký Ed25519 thất bại: {e}"))?;

    Ok(bie)
}

/// Chạy lệnh `demo-e2e`: sinh .BIE và ghi ra tệp.
pub fn run(output: &str, key: Option<&str>) -> Result<(), String> {
    let sk = match key {
        Some(path) => {
            let sk_bytes = fs::read(path).map_err(|e| format!("không đọc khóa '{path}': {e}"))?;
            <[u8; 32]>::try_from(sk_bytes).map_err(|_| "khóa bí mật phải đúng 32 byte".to_string())?
        }
        None => {
            let mut sk = [0u8; 32];
            crate::fill_random(&mut sk).map_err(|e| format!("sinh khóa ngẫu nhiên thất bại: {e}"))?;
            sk
        }
    };

    let bie = generate_demo_bie(&sk)?;
    let pk = bie_format::ed25519::secret_to_public(&sk);

    fs::write(output, &bie).map_err(|e| format!("không ghi '{output}': {e}"))?;
    println!("Đã sinh tệp .BIE kiểm thử E2E: '{output}' ({} byte)", bie.len());
    println!("  arch: x86_64 | entry: 0x{:016X} | base: 0x{:016X} | cap_mask: 0x{:08X} (UI)",
        TEXT_VADDR, PREFERRED_BASE, cap_mask::UI);
    println!("  Khóa công khai Ed25519: {}", hex_encode(&pk));
    println!("  Payload: LOG_STR -> TOAST -> SLEEP(100ms) -> unsupported(0x00FF) -> EXIT(0)");
    Ok(())
}

/// Mã hóa byte thành chuỗi hex lowercase.
fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Ghi chuỗi lệnh syscall x86_64 vào `code`:
///   mov eax, 0xFFFF; mov edi, svc; mov esi, fn; mov edx, arg1; syscall
fn emit_syscall(code: &mut Vec<u8>, service_id: u32, fn_id: u32, arg1: u64) {
    code.push(0xB8);
    code.extend_from_slice(&0xFFFFu32.to_le_bytes()); // mov eax, ABI_GATEWAY_ID = 0xFFFF
    code.push(0xBF);
    code.extend_from_slice(&service_id.to_le_bytes()); // mov edi, service_id
    code.push(0xBE);
    code.extend_from_slice(&fn_id.to_le_bytes());      // mov esi, fn_id
    code.push(0xBA);
    code.extend_from_slice(&(arg1 as u32).to_le_bytes()); // mov edx, arg1 (zero-extend sang RDX)
    code.push(0x0F);
    code.push(0x05);                                   // syscall
}

#[cfg(test)]
mod tests {
    use super::*;
    use bie_format::ed25519;

    #[test]
    fn demo_e2e_bie_passes_parse_and_verify() {
        let sk: [u8; 32] = [0x42; 32];
        let pk = ed25519::secret_to_public(&sk);
        let bie = generate_demo_bie(&sk).expect("sinh demo-e2e .BIE thất bại");

        // 1) Xác thực cấu trúc + SHA-256 payload.
        let parsed = bie_format::parse_bie(&bie).expect("demo-e2e .BIE phải parse OK");
        assert_eq!(parsed.header.arch, BieArch::X86_64);
        assert_eq!(parsed.header.cap_mask, cap_mask::UI);
        assert_eq!(parsed.section_count, 2);
        assert_eq!(parsed.import_count, 0);
        assert_eq!(parsed.reloc_count, 0);

        // 2) Xác thực chữ ký Ed25519.
        assert!(
            ed25519::verify_bie(&bie, &pk).is_ok(),
            "chữ ký Ed25519 của demo-e2e .BIE phải hợp lệ"
        );

        // 3) Kiểm tra các section.
        let sec_text = parsed.section_at(&bie, 0).unwrap();
        assert_eq!(sec_text.perms, perms::READ | perms::EXEC);
        let sec_rodata = parsed.section_at(&bie, 1).unwrap();
        assert_eq!(sec_rodata.perms, perms::READ);
    }

    #[test]
    fn demo_e2e_tampered_fails_verify() {
        let sk: [u8; 32] = [0x42; 32];
        let pk = ed25519::secret_to_public(&sk);
        let mut bie = generate_demo_bie(&sk).expect("sinh demo-e2e .BIE");
        // Đổi 1 byte trong vùng đã ký (cap_mask tại byte 16) -> chữ ký sai.
        bie[16] ^= 0x01;
        assert!(
            ed25519::verify_bie(&bie, &pk).is_err(),
            "tệp bị thay đổi phải không xác thực được"
        );
    }
}
