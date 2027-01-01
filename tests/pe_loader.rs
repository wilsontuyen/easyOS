#![allow(dead_code)]
#[path = "../kernel/src/pe_format.rs"]
mod pe_format;

use pe_format::*;
use std::collections::BTreeMap;

/// Không gian địa chỉ giả lập theo từng trang 4 KiB để kiểm chứng chính xác:
/// - Quyền hạn `W^X` (`writable`, `executable`) của từng trang được PE Loader cấp phát.
/// - Dữ liệu sau khi ánh xạ, vá `.reloc` (kể cả vắt qua ranh giới 2 trang 4 KiB) và điền `IAT`.
struct MockAddressSpace {
    pages: BTreeMap<u64, ([u8; 4096], bool, bool)>,
}

impl MockAddressSpace {
    fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
        }
    }

    fn page_perms(&self, page_base: u64) -> Option<(bool, bool)> {
        self.pages.get(&page_base).map(|&(_, w, x)| (w, x))
    }

    fn read_u32(&self, virt: u64) -> u32 {
        let mut b = [0u8; 4];
        self.read_bytes(virt, &mut b).unwrap();
        u32::from_le_bytes(b)
    }

    fn read_u64(&self, virt: u64) -> u64 {
        let mut b = [0u8; 8];
        self.read_bytes(virt, &mut b).unwrap();
        u64::from_le_bytes(b)
    }
}

impl PeAddressSpace for MockAddressSpace {
    fn map_page(
        &mut self,
        page_base_virt: u64,
        writable: bool,
        executable: bool,
    ) -> Result<(), &'static str> {
        assert_eq!(page_base_virt & 0xFFF, 0);
        let entry = self
            .pages
            .entry(page_base_virt)
            .or_insert(([0u8; 4096], writable, executable));
        entry.1 |= writable;
        entry.2 |= executable;
        Ok(())
    }

    fn read_bytes(&self, virt_addr: u64, dst: &mut [u8]) -> Result<(), &'static str> {
        for (i, slot) in dst.iter_mut().enumerate() {
            let cur = virt_addr + i as u64;
            let page = self
                .pages
                .get(&(cur & !0xFFFu64))
                .ok_or("read unmapped page")?;
            *slot = page.0[(cur & 0xFFFu64) as usize];
        }
        Ok(())
    }

    fn write_bytes(&mut self, virt_addr: u64, src: &[u8]) -> Result<(), &'static str> {
        for (i, &byte) in src.iter().enumerate() {
            let cur = virt_addr + i as u64;
            let page = self
                .pages
                .get_mut(&(cur & !0xFFFu64))
                .ok_or("write unmapped page")?;
            page.0[(cur & 0xFFFu64) as usize] = byte;
        }
        Ok(())
    }
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

fn sec_hdr(
    b: &mut [u8],
    o: usize,
    name: &[u8],
    vsize: u32,
    rva: u32,
    raw_size: u32,
    raw_ptr: u32,
    chars: u32,
) {
    let n = name.len().min(8);
    b[o..o + n].copy_from_slice(&name[..n]);
    put32(b, o + 8, vsize);
    put32(b, o + 12, rva);
    put32(b, o + 16, raw_size);
    put32(b, o + 20, raw_ptr);
    put32(b, o + 36, chars);
}

/// Xây dựng một tệp PE32 (32-bit `0x014C` / `0x010B`) đầy đủ gồm 4 section (`.text`, `.rdata`, `.data`, `.reloc`),
/// import 2 DLL (`KERNEL32.dll` bằng tên + ordinal, `USER32.dll` với `OriginalFirstThunk == 0`),
/// và có cả relocation vắt ngang ranh giới 2 trang 4 KiB (`RVA 0x3FFE`, dữ liệu `.data` 2 trang).
fn make_rich_pe32(relocs_stripped: bool) -> Vec<u8> {
    let mut b = vec![0u8; 0x1000];
    put16(&mut b, 0x00, IMAGE_DOS_SIGNATURE);
    put32(&mut b, 0x3C, 0x80);
    put32(&mut b, 0x80, IMAGE_NT_SIGNATURE);

    let mut chars = IMAGE_FILE_EXECUTABLE_IMAGE | 0x0100;
    if relocs_stripped {
        chars |= IMAGE_FILE_RELOCS_STRIPPED;
    }
    put16(&mut b, 0x84, IMAGE_FILE_MACHINE_I386);
    put16(&mut b, 0x86, 4);
    put16(&mut b, 0x94, 224);
    put16(&mut b, 0x96, chars);

    let opt = 0x98;
    put16(&mut b, opt + 0x00, IMAGE_NT_OPTIONAL_HDR32_MAGIC);
    put32(&mut b, opt + 0x10, 0x1000); // EntryPoint
    put32(&mut b, opt + 0x14, 0x1000); // BaseOfCode
    put32(&mut b, opt + 0x18, 0x2000); // BaseOfData
    put32(&mut b, opt + 0x1C, 0x0040_0000); // Preferred ImageBase
    put32(&mut b, opt + 0x20, 0x1000); // SectionAlignment
    put32(&mut b, opt + 0x24, 0x0200); // FileAlignment
    put32(&mut b, opt + 0x38, 0x6000); // SizeOfImage (0x0000..0x6000, .data occupies 0x3000..0x5000)
    put32(&mut b, opt + 0x3C, 0x0400); // SizeOfHeaders
    put16(&mut b, opt + 0x44, 2); // WINDOWS_GUI
    put32(&mut b, opt + 0x5C, 16);
    // DataDir[1] IMPORT: RVA 0x2030, size 60 (3 descriptors: KERNEL32, USER32, NULL)
    put32(&mut b, opt + 0x60 + 1 * 8, 0x2030);
    put32(&mut b, opt + 0x60 + 1 * 8 + 4, 60);
    // DataDir[5] BASERELOC: RVA 0x5000, size 16
    put32(&mut b, opt + 0x60 + 5 * 8, 0x5000);
    put32(&mut b, opt + 0x60 + 5 * 8 + 4, 16);

    let sh = 0x178;
    sec_hdr(&mut b, sh, b".text", 0x40, 0x1000, 0x200, 0x400, IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ);
    sec_hdr(&mut b, sh + 40, b".rdata", 0xE0, 0x2000, 0x200, 0x600, IMAGE_SCN_MEM_READ);
    // .data có VirtualSize = 0x1100 (2 trang: 0x3000..0x4100), SizeOfRawData = 0x400 (0x800..0xC00)
    // nhưng mở rộng mảng để chứa cả cross-page tại 0x3FFE:
    b.resize(0x1400, 0);
    sec_hdr(&mut b, sh + 80, b".data", 0x1010, 0x3000, 0x1010, 0x800, IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE);
    b.resize(0x1C00, 0);
    sec_hdr(&mut b, sh + 120, b".reloc", 0x20, 0x5000, 0x200, 0x1900, IMAGE_SCN_MEM_READ);

    // .text (file 0x400, RVA 0x1000): đặt con trỏ tuyệt đối 0x0040_3000 tại RVA 0x1004
    put32(&mut b, 0x404, 0x0040_3000);

    // .rdata (file 0x600, RVA 0x2000):
    // KERNEL32 IAT @ 0x2000 (2 entries + null = 12B): [by-name ExitProcess, by-ordinal #15, 0]
    put32(&mut b, 0x600 + 0x00, 0x2090);
    put32(&mut b, 0x600 + 0x04, 0x8000_000F);
    // KERNEL32 ILT @ 0x2010:
    put32(&mut b, 0x600 + 0x10, 0x2090);
    put32(&mut b, 0x600 + 0x14, 0x8000_000F);
    // USER32 IAT-only (OriginalFirstThunk = 0) @ 0x2020: [by-name MessageBoxA, 0]
    put32(&mut b, 0x600 + 0x20, 0x20A0);

    // Import Descriptor 0 (KERNEL32) @ 0x2030:
    put32(&mut b, 0x600 + 0x30, 0x2010); // OFT
    put32(&mut b, 0x600 + 0x3C, 0x2070); // Name
    put32(&mut b, 0x600 + 0x40, 0x2000); // FT
    // Import Descriptor 1 (USER32, OFT == 0!) @ 0x2044:
    put32(&mut b, 0x600 + 0x44, 0); // OFT = 0 -> fallback sang FirstThunk!
    put32(&mut b, 0x600 + 0x50, 0x2080); // Name
    put32(&mut b, 0x600 + 0x54, 0x2020); // FT
    // Strings & IMAGE_IMPORT_BY_NAME:
    b[0x600 + 0x70..0x600 + 0x70 + 13].copy_from_slice(b"KERNEL32.DLL\0");
    b[0x600 + 0x80..0x600 + 0x80 + 11].copy_from_slice(b"user32.dll\0");
    put16(&mut b, 0x600 + 0x90, 0x0012);
    b[0x600 + 0x92..0x600 + 0x92 + 12].copy_from_slice(b"ExitProcess\0");
    put16(&mut b, 0x600 + 0xA0, 0x01AB);
    b[0x600 + 0xA2..0x600 + 0xA2 + 12].copy_from_slice(b"MessageBoxA\0");

    // .data (file 0x800, RVA 0x3000):
    // Đặt một con trỏ 32-bit vắt ngang ranh giới 2 trang 4 KiB tại RVA 0x3FFE (2 byte ở trang 0x3000, 2 byte ở trang 0x4000)!
    put32(&mut b, 0x800 + 0x0FFE, 0x0040_1000);

    // .reloc (file 0x1900, RVA 0x5000):
    // Block 1 (12B): page 0x1000 -> HIGHLOW +0x004 + ABSOLUTE pad
    // Block 2 (12B): page 0x3000 -> HIGHLOW +0xFFE (cross-page!) + ABSOLUTE pad
    put32(&mut b, opt + 0x60 + 5 * 8 + 4, 24);
    put32(&mut b, 0x1900, 0x1000);
    put32(&mut b, 0x1904, 12);
    put16(&mut b, 0x1908, (IMAGE_REL_BASED_HIGHLOW << 12) | 0x004);
    put16(&mut b, 0x190A, 0);

    put32(&mut b, 0x190C, 0x3000);
    put32(&mut b, 0x1910, 12);
    put16(&mut b, 0x1914, (IMAGE_REL_BASED_HIGHLOW << 12) | 0xFFE);
    put16(&mut b, 0x1916, 0);

    b
}

/// Xây dựng tệp PE32+ (64-bit `0x8664` / `0x020B`) kiểm thử `DIR64` relocation và 64-bit IAT (cả Name & Ordinal).
fn make_rich_pe64() -> Vec<u8> {
    let mut b = vec![0u8; 0xC00];
    put16(&mut b, 0x00, IMAGE_DOS_SIGNATURE);
    put32(&mut b, 0x3C, 0x80);
    put32(&mut b, 0x80, IMAGE_NT_SIGNATURE);

    put16(&mut b, 0x84, IMAGE_FILE_MACHINE_AMD64);
    put16(&mut b, 0x86, 4);
    put16(&mut b, 0x94, 240);
    put16(&mut b, 0x96, IMAGE_FILE_EXECUTABLE_IMAGE | 0x0020);

    let opt = 0x98;
    put16(&mut b, opt + 0x00, IMAGE_NT_OPTIONAL_HDR64_MAGIC);
    put32(&mut b, opt + 0x10, 0x1000);
    put32(&mut b, opt + 0x14, 0x1000);
    put64(&mut b, opt + 0x18, 0x0000_0001_4000_0000);
    put32(&mut b, opt + 0x20, 0x1000);
    put32(&mut b, opt + 0x24, 0x0200);
    put32(&mut b, opt + 0x38, 0x5000);
    put32(&mut b, opt + 0x3C, 0x0400);
    put16(&mut b, opt + 0x44, 3);
    put32(&mut b, opt + 0x6C, 16);
    put32(&mut b, opt + 0x70 + 1 * 8, 0x2030);
    put32(&mut b, opt + 0x70 + 1 * 8 + 4, 40);
    put32(&mut b, opt + 0x70 + 5 * 8, 0x4000);
    put32(&mut b, opt + 0x70 + 5 * 8 + 4, 12);

    let sh = 0x188;
    sec_hdr(&mut b, sh, b".text", 0x20, 0x1000, 0x200, 0x400, IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ);
    sec_hdr(&mut b, sh + 40, b".rdata", 0x90, 0x2000, 0x200, 0x600, IMAGE_SCN_MEM_READ);
    sec_hdr(&mut b, sh + 80, b".data", 0x20, 0x3000, 0x200, 0x800, IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE);
    sec_hdr(&mut b, sh + 120, b".reloc", 0x10, 0x4000, 0x200, 0xA00, IMAGE_SCN_MEM_READ);

    // .rdata: 64-bit IAT @ 0x2000 (2 slots + null = 24B), ILT @ 0x2018 (24B), Desc @ 0x2030
    put64(&mut b, 0x600 + 0x00, 0x2070);
    put64(&mut b, 0x600 + 0x08, 0x8000_0000_0000_002A);
    put64(&mut b, 0x600 + 0x18, 0x2070);
    put64(&mut b, 0x600 + 0x20, 0x8000_0000_0000_002A);

    put32(&mut b, 0x600 + 0x30, 0x2018);
    put32(&mut b, 0x600 + 0x3C, 0x2058);
    put32(&mut b, 0x600 + 0x40, 0x2000);
    b[0x600 + 0x58..0x600 + 0x58 + 11].copy_from_slice(b"WS2_32.dll\0");
    put16(&mut b, 0x600 + 0x70, 9);
    let wsa = b"WSAStartup\0";
    b[0x600 + 0x72..0x600 + 0x72 + wsa.len()].copy_from_slice(wsa);

    // .data: 64-bit pointer at RVA 0x3008
    put64(&mut b, 0x808, 0x0000_0001_4000_1000);

    // .reloc: DIR64 at RVA 0x3008
    put32(&mut b, 0xA00, 0x3000);
    put32(&mut b, 0xA04, 12);
    put16(&mut b, 0xA08, (IMAGE_REL_BASED_DIR64 << 12) | 0x008);
    put16(&mut b, 0xA0A, 0);

    b
}

#[test]
fn pe32_parsing_wx_permissions_cross_page_reloc_and_iat_resolution() {
    let pe = make_rich_pe32(false);
    let headers = parse_pe_headers(&pe).expect("valid PE32");
    assert_eq!(headers.arch, PeArch::Pe32);
    assert_eq!(headers.preferred_image_base, 0x0040_0000);
    assert_eq!(headers.section_count, 4);

    // 1. Kiểm tra quét Import tĩnh trực tiếp trên file (chưa map RAM)
    let mut found = Vec::new();
    let count = inspect_pe_imports(&pe, &headers, |imp| {
        found.push((imp.dll_name.to_string(), imp.iat_rva, match imp.symbol {
            ImportSymbol::Name { hint, name } => format!("{name}@{hint}"),
            ImportSymbol::Ordinal(ord) => format!("#{ord}"),
        }));
        Ok(())
    })
    .expect("inspect imports");
    assert_eq!(count, 3);
    assert_eq!(
        found,
        vec![
            ("KERNEL32.DLL".to_string(), 0x2000, "ExitProcess@18".to_string()),
            ("KERNEL32.DLL".to_string(), 0x2004, "#15".to_string()),
            ("user32.dll".to_string(), 0x2020, "MessageBoxA@427".to_string()),
        ]
    );

    // 2. Kiểm tra nạp lệch ImageBase (0x0040_0000 -> 0x0090_0000, delta = +0x0050_0000)
    let mut space = MockAddressSpace::new();
    let summary = load_pe_into_address_space(&pe, &mut space, Some(0x0090_0000), |dll, sym| {
        match (dll.to_ascii_lowercase().as_str(), sym) {
            ("kernel32.dll", ImportSymbol::Name { name: "ExitProcess", .. }) => Ok(0x7100_0010),
            ("kernel32.dll", ImportSymbol::Ordinal(15)) => Ok(0x7100_0020),
            ("user32.dll", ImportSymbol::Name { name: "MessageBoxA", .. }) => Ok(0x7200_0030),
            _ => Err("unknown import"),
        }
    })
    .expect("load relocated PE32");

    assert_eq!(summary.arch, PeArch::Pe32);
    assert_eq!(summary.image_base, 0x0090_0000);
    assert_eq!(summary.entry_point, 0x0090_1000);
    assert_eq!(summary.relocations_applied, 2);
    assert_eq!(summary.imports_resolved, 3);

    // Kiểm tra quyền trang W^X: Headers(R+NX), .text(R+X), .rdata(R+NX), .data(RW+NX)
    assert_eq!(space.page_perms(0x0090_0000), Some((false, false)));
    assert_eq!(space.page_perms(0x0090_1000), Some((false, true)));
    assert_eq!(space.page_perms(0x0090_2000), Some((false, false)));
    assert_eq!(space.page_perms(0x0090_3000), Some((true, false)));
    assert_eq!(space.page_perms(0x0090_4000), Some((true, false)));

    // Kiểm tra cả relocation thường (.text+4) và relocation vắt ngang ranh giới 2 trang (.data+0xFFE)
    assert_eq!(space.read_u32(0x0090_1004), 0x0090_3000);
    assert_eq!(space.read_u32(0x0090_3FFE), 0x0090_1000);

    // Kiểm tra cả 3 ô IAT trong .rdata chỉ đọc đã được điền đúng địa chỉ thunk 32-bit
    assert_eq!(space.read_u32(0x0090_2000), 0x7100_0010);
    assert_eq!(space.read_u32(0x0090_2004), 0x7100_0020);
    assert_eq!(space.read_u32(0x0090_2008), 0);
    assert_eq!(space.read_u32(0x0090_2020), 0x7200_0030);

    // 3. Kiểm tra nạp lệch xuống địa chỉ THẤP hơn Preferred ImageBase (0x0040_0000 -> 0x0020_0000, delta âm!)
    let mut low_space = MockAddressSpace::new();
    load_pe_into_address_space(&pe, &mut low_space, Some(0x0020_0000), |_, _| Ok(0x7000_0000))
        .expect("negative delta relocation");
    assert_eq!(low_space.read_u32(0x0020_1004), 0x0020_3000);
    assert_eq!(low_space.read_u32(0x0020_3FFE), 0x0020_1000);

    // 4. Từ chối nếu địa chỉ thunk trả về cho PE32 vượt quá 32-bit (> u32::MAX)
    let mut overflow_space = MockAddressSpace::new();
    assert!(
        load_pe_into_address_space(&pe, &mut overflow_space, None, |_, _| Ok(0x1_0000_0000)).is_err(),
        "PE32 IAT must reject >4GiB thunk address"
    );
}

#[test]
fn pe64_dir64_relocation_and_64bit_iat_resolution() {
    let pe64 = make_rich_pe64();
    let headers = parse_pe_headers(&pe64).expect("valid PE32+");
    assert_eq!(headers.arch, PeArch::Pe64);

    let mut space = MockAddressSpace::new();
    let new_base = 0x0000_0012_8000_0000u64;
    let summary = load_pe_into_address_space(&pe64, &mut space, Some(new_base), |dll, sym| {
        assert!(ascii_eq_ignore_case(dll, "ws2_32.dll"));
        match sym {
            ImportSymbol::Name { name: "WSAStartup", hint: 9 } => Ok(0x0000_007F_0000_1111),
            ImportSymbol::Ordinal(42) => Ok(0x0000_007F_0000_2222),
            _ => Err("unexpected Winsock import"),
        }
    })
    .expect("load relocated PE32+");

    assert_eq!(summary.relocations_applied, 1);
    assert_eq!(summary.imports_resolved, 2);
    assert_eq!(space.read_u64(new_base + 0x3008), new_base + 0x1000);
    assert_eq!(space.read_u64(new_base + 0x2000), 0x0000_007F_0000_1111);
    assert_eq!(space.read_u64(new_base + 0x2008), 0x0000_007F_0000_2222);
}

#[test]
fn rejects_relocs_stripped_malformed_headers_and_address_space_violations() {
    // 1. RELOCS_STRIPPED phải cho phép nạp đúng ImageBase nhưng từ chối khi nạp lệch ImageBase
    let stripped = make_rich_pe32(true);
    let mut ok_space = MockAddressSpace::new();
    assert!(
        load_pe_into_address_space(&stripped, &mut ok_space, None, |_, _| Ok(0x7000_0000)).is_ok()
    );
    let mut reloc_space = MockAddressSpace::new();
    assert!(
        load_pe_into_address_space(&stripped, &mut reloc_space, Some(0x0060_0000), |_, _| Ok(0x7000_0000)).is_err()
    );

    // 2. Không gian địa chỉ không hợp lệ: vùng NULL (< 0x10000), PE32 >= 2 GiB, PE64 >= 512 GiB
    let pe32 = make_rich_pe32(false);
    let mut s = MockAddressSpace::new();
    assert!(load_pe_into_address_space(&pe32, &mut s, Some(0x0000_0000), |_, _| Ok(0x7000_0000)).is_err());
    assert!(load_pe_into_address_space(&pe32, &mut s, Some(0x8000_0000), |_, _| Ok(0x7000_0000)).is_err());

    let pe64 = make_rich_pe64();
    assert!(load_pe_into_address_space(&pe64, &mut s, Some(0x0000_0080_0000_0000), |_, _| Ok(0x7000_0000)).is_err());

    // 3. Machine type và Optional Header Magic lệch nhau (I386 + PE32+ 0x020B)
    let mut mismatch = make_rich_pe32(false);
    put16(&mut mismatch, 0x98, IMAGE_NT_OPTIONAL_HDR64_MAGIC);
    assert!(parse_pe_headers(&mismatch).is_err());

    // 4. Kiến trúc lạ (ARM64 = 0xAA64)
    let mut arm64 = make_rich_pe64();
    put16(&mut arm64, 0x84, 0xAA64);
    assert!(parse_pe_headers(&arm64).is_err());

    // 5. EntryPoint nằm ngoài SizeOfImage
    let mut bad_ep = make_rich_pe32(false);
    put32(&mut bad_ep, 0x98 + 0x10, 0x9999_0000);
    assert!(parse_pe_headers(&bad_ep).is_err());

    // 6. Section có RVA tràn khỏi SizeOfImage
    let mut bad_sec = make_rich_pe32(false);
    put32(&mut bad_sec, 0x178 + 12, 0x7000);
    assert!(parse_pe_headers(&bad_sec).is_err());

    // 7. Mọi bản cắt cụt phần đầu Header đều phải bị từ chối an toàn không panic
    for len in 0..0x178 + 160 {
        assert!(parse_pe_headers(&pe32[..len]).is_err(), "accepted truncated len={len}");
    }
}
