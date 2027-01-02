//! Tạo tệp `.BIE` kiểm thử end-to-end (E2E) cho Easy OS.
//!
//! Lệnh: `bie-studio demo-e2e -o <out.bie> [--key <privkey.bin>]`
//!
//! Sinh payload mã máy x86_64 gọi trực tiếp cổng Native ABI (`syscall`, RAX = 0xFFFF),
//! đóng gói thành `.BIE` v1 (`cap_mask = UI`), ký Ed25519 và ghi ra tệp.

use crate::model::{align_up, ExeFile, ExeSection, ExeImport};
use bie_format::{self, cap_mask, call_conv, perms, BieArch};
use std::fs;

const PREFERRED_BASE: u64 = 0x0000_0000_4000_0000;
const TEXT_VADDR: u64 = PREFERRED_BASE;        // .text (R|X) tại base
const RODATA_VADDR: u64 = PREFERRED_BASE + 0x1000; // .rodata (R) tại trang kế tiếp
const DATA_VADDR: u64 = PREFERRED_BASE + 0x2000; // .data (R|W) tại trang kế tiếp: bảng IAT + đối số + buffer dòng lệnh
const PAGE_SIZE: u64 = 4096;

const TOAST_MSG: &str = "BIE E2E: Chay thanh cong!";

// Bố cục .data (tất cả u64 LE, file_size = 0xB0, vsize = 4 KiB):
// +0x00: IAT[easy.sys::GET_CMD_LINE]  (ban đầu 0, loader vá vào địa chỉ thunk)
// +0x08: IAT[easy.sys::LOG_STR]       (ban đầu 0, loader vá vào địa chỉ thunk)
// +0x10: đối số GET_CMD_LINE: (cmd_buf_ptr, buf_len)
// +0x20: đối số LOG_STR:     (msg_ptr, msg_len=0; .text ghi msg_len từ rax)
// +0x30: CMD_BUF[128]:        buffer nhận chuỗi dòng lệnh từ GET_CMD_LINE
const IAT_GET_CMDLINE: u64 = DATA_VADDR + 0x00;
const IAT_LOG_STR: u64 = DATA_VADDR + 0x08;
const ARG_GET_CMDLINE: u64 = DATA_VADDR + 0x10;
const ARG_LOG_STR: u64 = DATA_VADDR + 0x20;
const CMD_BUF: u64 = DATA_VADDR + 0x30;
const CMD_BUF_LEN: u64 = 128;

/// Sinh (đã ký Ed25519) bytes tệp `.BIE` E2E, dùng khóa bí mật `sk`.
pub fn generate_demo_bie(sk: &[u8; 32]) -> Result<Vec<u8>, String> {
    // --- 1. Xây dựng dữ liệu .rodata ---
    let toast_msg_bytes = TOAST_MSG.as_bytes();

    let mut rodata = vec![0u8; 0x70];
    // Chuỗi TOAST tại offset 0x14 ("BIE E2E: Chay thanh cong!\0" = 29 byte)
    rodata[0x14..0x14 + toast_msg_bytes.len()].copy_from_slice(toast_msg_bytes);

    // Struct đối số TOAST tại offset 0x50: (msg_ptr, msg_len, duration_secs)
    rodata[0x50..0x58].copy_from_slice(&(RODATA_VADDR + 0x14).to_le_bytes());          // msg_ptr
    rodata[0x58..0x60].copy_from_slice(&(toast_msg_bytes.len() as u64).to_le_bytes()); // msg_len = 28
    rodata[0x60..0x68].copy_from_slice(&5u64.to_le_bytes());                            // duration_secs = 5

    // --- 2. Xây dựng dữ liệu .data (R|W): bảng IAT giả lập + cấu trúc đối số + buffer dòng lệnh ---
    let mut data = vec![0u8; (CMD_BUF - DATA_VADDR) as usize + CMD_BUF_LEN as usize];
    // +0x10: đối số GET_CMD_LINE: (cmd_buf_ptr = CMD_BUF, buf_len = 128)
    data[0x10..0x18].copy_from_slice(&CMD_BUF.to_le_bytes());
    data[0x18..0x20].copy_from_slice(&CMD_BUF_LEN.to_le_bytes());
    // +0x20: đối số LOG_STR: (msg_ptr = CMD_BUF, msg_len = 0; .text ghi msg_len từ rax)
    data[0x20..0x28].copy_from_slice(&CMD_BUF.to_le_bytes());
    // +0x00/+0x08: ô IAT để 0, loader sẽ vá vào địa chỉ thunk của easy.sys::GET_CMD_LINE / easy.sys::LOG_STR.

    // --- 3. Xây dựng mã máy .text (x86_64, gọi gián tiếp qua bảng IAT) ---
    let mut text = Vec::new();
    // mov edx, &đối_số_GET_CMD_LINE   (RDX = user_arg1 mà thunk/syscall đọc)
    emit_mov_edx_imm32(&mut text, ARG_GET_CMDLINE);
    // call qword ptr [rip + disp32] -> IAT[easy.sys::GET_CMD_LINE]
    //    RAX = số byte đã đọc (độ dài dòng lệnh của tiến trình)
    emit_call_rip_indirect(&mut text, TEXT_VADDR, IAT_GET_CMDLINE);
    // mov [đối_số_LOG_STR + 8], rdx   (msg_len = out = số byte GET_CMD_LINE vừa đọc; RAX là status=0)
    emit_mov_rip_mem_rdx(&mut text, TEXT_VADDR, ARG_LOG_STR + 8);
    // mov edx, &đối_số_LOG_STR
    emit_mov_edx_imm32(&mut text, ARG_LOG_STR);
    // call qword ptr [rip + disp32] -> IAT[easy.sys::LOG_STR]
    //    in "[BIE-APP] <dòng lệnh>" vào Nhật ký hệ thống
    emit_call_rip_indirect(&mut text, TEXT_VADDR, IAT_LOG_STR);
    emit_syscall(&mut text, 4, 2, RODATA_VADDR + 0x50);    // easy.ui::TOAST(args = 0x40010050)
    emit_syscall(&mut text, 1, 6, 100);                    // easy.sys::SLEEP(100ms)
    emit_syscall(&mut text, 1, 0x00FF, 0);                 // hàm chưa hỗ trợ (Adaptive Fallback)
    emit_syscall(&mut text, 1, 1, 0);                      // easy.sys::EXIT(0)
    text.push(0x0F); text.push(0x0B);                       // ud2 (an toàn nếu syscall quay về)

    // --- 4. Xây dựng ExeFile ---
    let image_end = DATA_VADDR.checked_add(PAGE_SIZE).ok_or("tràn số image_end")?;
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
            ExeSection {
                name: ".data".into(),
                vaddr: DATA_VADDR,
                vsize: PAGE_SIZE,
                file_offset: 0,
                file_size: data.len() as u64,
                perms: perms::READ | perms::WRITE,
                data,
            },
        ],
        imports: vec![
            // easy.sys::GET_CMD_LINE (service=1, fn=9) vá vào ô IAT đầu tiên của .data.
            ExeImport {
                dll: "kernel32.dll".into(),
                name: "GetCommandLineA".into(),
                patch_vaddr: IAT_GET_CMDLINE,
                call_conv: call_conv::SYSV64,
            },
            // easy.sys::LOG_STR (service=1, fn=10) vá vào ô IAT thứ hai của .data.
            ExeImport {
                dll: "kernel32.dll".into(),
                name: "OutputDebugStringA".into(),
                patch_vaddr: IAT_LOG_STR,
                call_conv: call_conv::SYSV64,
            },
        ],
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
    println!("  Payload: GET_CMD_LINE(IAT) -> LOG_STR(IAT) -> TOAST -> SLEEP(100ms) -> unsupported(0x00FF) -> EXIT(0)");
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

/// Ghi `mov edx, imm32` vào `code` (imm32 zero-extend sang RDX trong x86_64).
fn emit_mov_edx_imm32(code: &mut Vec<u8>, imm: u64) {
    code.push(0xBA);
    code.extend_from_slice(&(imm as u32).to_le_bytes());
}

/// Ghi `call qword ptr [rip + disp32]` vào `code` nhảy gián tiếp qua ô nhớ
/// `target_vaddr` (ô IAT đã loader vá địa chỉ thunk Native ABI).
/// `code_vaddr_base` là VA của byte đầu `code`; disp32 tính sao cho
/// `RIP(lệnh sau) + disp32 == target_vaddr`.
fn emit_call_rip_indirect(code: &mut Vec<u8>, code_vaddr_base: u64, target_vaddr: u64) {
    code.push(0xFF);
    code.push(0x15); // FF 15 modrm=05: call qword ptr [rip + disp32]
    let next_rip = code_vaddr_base + code.len() as u64 + 4; // byte ngay sau lệnh (disp32 chưa ghi)
    let disp = target_vaddr as i64 - next_rip as i64;
    code.extend_from_slice(&(disp as u32).to_le_bytes());
}

/// Ghi `mov [rip + disp32], rdx` vào `code` lưu RDX vào `target_vaddr`.
/// Dùng để lưu `out` (trong RDX sau syscall) vào trường `msg_len` của đối số LOG_STR.
fn emit_mov_rip_mem_rdx(code: &mut Vec<u8>, code_vaddr_base: u64, target_vaddr: u64) {
    code.push(0x48);
    code.push(0x89);
    code.push(0x15); // REX.W 89 15 modrm=05: mov qword ptr [rip + disp32], rdx
    let next_rip = code_vaddr_base + code.len() as u64 + 4;
    let disp = target_vaddr as i64 - next_rip as i64;
    code.extend_from_slice(&(disp as u32).to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use bie_format::{ed25519, service};

    #[test]
    fn demo_e2e_bie_passes_parse_and_verify() {
        let sk: [u8; 32] = [0x42; 32];
        let pk = ed25519::secret_to_public(&sk);
        let bie = generate_demo_bie(&sk).expect("sinh demo-e2e .BIE thất bại");

        // 1) Xác thực cấu trúc + SHA-256 payload.
        let parsed = bie_format::parse_bie(&bie).expect("demo-e2e .BIE phải parse OK");
        assert_eq!(parsed.header.arch, BieArch::X86_64);
        assert_eq!(parsed.header.cap_mask, cap_mask::UI);
        assert_eq!(parsed.section_count, 3);
        // Import Thunk: ≥ 2 mục (GET_CMD_LINE + LOG_STR), mỗi mục vá vào .data.
        assert!(parsed.import_count >= 2, "phải có ít nhất 2 mục import");
        assert_eq!(parsed.reloc_count, 0);

        // 2) Xác thực chữ ký Ed25519.
        assert!(
            ed25519::verify_bie(&bie, &pk).is_ok(),
            "chữ ký Ed25519 của demo-e2e .BIE phải hợp lệ"
        );

        // 3) Kiểm tra các section (.data phải có quyền READ | WRITE, không EXEC → tuân W^X).
        let sec_text = parsed.section_at(&bie, 0).unwrap();
        assert_eq!(sec_text.perms, perms::READ | perms::EXEC);
        let sec_rodata = parsed.section_at(&bie, 1).unwrap();
        assert_eq!(sec_rodata.perms, perms::READ);
        let sec_data = parsed.section_at(&bie, 2).unwrap();
        assert_eq!(sec_data.perms, perms::READ | perms::WRITE);

        // 4) Kiểm tra bảng Import: easy.sys::GET_CMD_LINE (1, 9) và easy.sys::LOG_STR (1, 10).
        let imp_get_cmd_line = parsed.import_at(&bie, 0).unwrap();
        assert_eq!(imp_get_cmd_line.service_id, service::EASY_SYS);
        assert_eq!(imp_get_cmd_line.fn_id, 9); // easy.sys::GET_CMD_LINE
        assert_eq!(imp_get_cmd_line.patch_vaddr, IAT_GET_CMDLINE);
        let imp_log_str = parsed.import_at(&bie, 1).unwrap();
        assert_eq!(imp_log_str.service_id, service::EASY_SYS);
        assert_eq!(imp_log_str.fn_id, 10); // easy.sys::LOG_STR
        assert_eq!(imp_log_str.patch_vaddr, IAT_LOG_STR);
    }

    /// Kiểm tra trực tiếp mã nhị phân `.text`: 2 lệnh `call [rip + disp32]` và 1 lệnh
    /// `mov [rip + disp32], rdx` phải tính toán đúng disp32 sao cho nhảy/lưu đến đúng
    /// ô IAT và trường `msg_len` của đối số LOG_STR.
    #[test]
    fn demo_e2e_indirect_call_disp32_correct() {
        let sk: [u8; 32] = [0x42; 32];
        let bie = generate_demo_bie(&sk).expect("sinh demo-e2e .BIE thất bại");
        let parsed = bie_format::parse_bie(&bie).expect("demo-e2e .BIE phải parse OK");

        // Lấy bytes .text (section 0).
        let sec_text = parsed.section_at(&bie, 0).unwrap();
        let text = &bie[sec_text.file_offset as usize..][..sec_text.file_size as usize];
        let text_base = TEXT_VADDR;

        /// Tìm vị trí đầu tiên của `needle` từ `start`.
        fn find_pattern(bytes: &[u8], needle: &[u8], mut start: usize) -> Option<usize> {
            while start + needle.len() <= bytes.len() {
                if bytes[start..start + needle.len()] == *needle {
                    return Some(start);
                }
                start += 1;
            }
            None
        }

        /// Đọc i32 LE tại `pos`.
        fn read_disp32(bytes: &[u8], pos: usize) -> i32 {
            i32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
        }

        // 2 lệnh `call [rip + disp32]` (FF 15).
        let mut calls: Vec<usize> = Vec::new();
        let mut pos = 0;
        while let Some(p) = find_pattern(text, &[0xFF, 0x15], pos) {
            calls.push(p);
            pos = p + 1;
        }
        assert_eq!(calls.len(), 2, "phải có đúng 2 lệnh call [rip + disp32]");

        // Lần đầu: call IAT_GET_CMDLINE.
        let disp0 = read_disp32(text, calls[0] + 2);
        let next_rip0 = text_base + (calls[0] + 6) as u64;
        assert_eq!(
            (next_rip0 as i64 + disp0 as i64) as u64,
            IAT_GET_CMDLINE,
            "call GET_CMD_LINE phải nhảy đến IAT_GET_CMDLINE"
        );

        // 1 lệnh `mov [rip + disp32], rdx` (48 89 15).
        let mut movs: Vec<usize> = Vec::new();
        pos = 0;
        while let Some(p) = find_pattern(text, &[0x48, 0x89, 0x15], pos) {
            movs.push(p);
            pos = p + 1;
        }
        assert_eq!(movs.len(), 1, "phải có đúng 1 lệnh mov [rip + disp32], rdx");
        let disp_mov = read_disp32(text, movs[0] + 3);
        let next_rip_mov = text_base + (movs[0] + 7) as u64;
        assert_eq!(
            (next_rip_mov as i64 + disp_mov as i64) as u64,
            ARG_LOG_STR + 8,
            "mov [rip + disp32], rdx phải lưu vào msg_len của đối số LOG_STR"
        );

        // Lần thứ hai: call IAT_LOG_STR.
        let disp1 = read_disp32(text, calls[1] + 2);
        let next_rip1 = text_base + (calls[1] + 6) as u64;
        assert_eq!(
            (next_rip1 as i64 + disp1 as i64) as u64,
            IAT_LOG_STR,
            "call LOG_STR phải nhảy đến IAT_LOG_STR"
        );

        // Thứ tự đúng: GET_CMD_LINE → lưu msg_len → LOG_STR.
        assert!(calls[0] < movs[0] && movs[0] < calls[1]);

        // Xác nhận layout .data: log_args.msg_ptr == cmd_args.buf_ptr == CMD_BUF.
        let sec_data = parsed.section_at(&bie, 2).unwrap();
        let data_off = sec_data.file_offset as usize;
        let data = &bie[data_off..][..sec_data.file_size as usize];
        let cmd_buf_bytes = CMD_BUF.to_le_bytes();
        assert_eq!(&data[0x10..0x18], &cmd_buf_bytes, "cmd_args.buf_ptr phải bằng CMD_BUF");
        assert_eq!(
            &data[0x20..0x28],
            &cmd_buf_bytes,
            "log_args.msg_ptr phải bằng cmd_args.buf_ptr bằng CMD_BUF"
        );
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
