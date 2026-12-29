use std::path::PathBuf;
#[path = "build_support/iso.rs"]
mod iso;

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn put32(b: &mut [u8], o: usize, n: u32) {
    b[o..o + 4].copy_from_slice(&n.to_le_bytes());
}

/// Trích xuất toàn bộ slice phân vùng FAT từ ảnh MBR (`bios.img`).
///
/// Vị trí phân vùng FAT (Slot 1, offset 462 trong MBR): `start_lba` ở +32,
/// số sector ở +48. Trả về slice `image[start_lba*512 .. (start_lba+sectors)*512]`.
fn read_bios_fat_partition(image: &[u8]) -> Option<&[u8]> {
    if image.len() < 478 {
        return None;
    }
    let start_lba = u32::from_le_bytes(image[470..474].try_into().ok()?) as usize;
    let sectors = u32::from_le_bytes(image[474..478].try_into().ok()?) as usize;
    let start = start_lba.checked_mul(512)?;
    let end = start.checked_add(sectors.checked_mul(512)?)?;
    image.get(start..end)
}

fn main() {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let kernel = PathBuf::from(std::env::var_os("CARGO_BIN_FILE_KERNEL_kernel").unwrap());
    println!("cargo:rerun-if-env-changed=EASYOS_EXPORT_ISO");
    println!("cargo:rerun-if-env-changed=EASYOS_EXPORT_DIR");
    println!("cargo:rerun-if-changed={}", kernel.display());
    println!("cargo:rerun-if-changed=build_support/iso.rs");
    println!("cargo:rerun-if-changed=tools/iso_boot");
    println!("cargo:rerun-if-changed=tools/firmware/wifi");
    println!("cargo:rerun-if-changed=tools/fonts/JetBrainsMono-OFL.txt");
    // This path intentionally never exists: every explicit build exports a new version,
    // including builds where the kernel itself is already cached.
    println!(
        "cargo:rerun-if-changed={}",
        out_dir.join("always-export-iso").display()
    );

    // Cùng BootConfig cho cả BIOS và UEFI.
    // frame_buffer_logging = false: man hinh khoi dong sach, khong co chu log
    // trang cua bootloader che mat logo Easy OS.
    // serial_logging = false: tranh treo cong COM1 tren dong may Dell Precision 7920.
    // frame_buffer 4K: yeu cau UEFI GOP chon do phan giai 3840x2160 neu may ho tro.
    let mut boot_config = bootloader::BootConfig::default();
    boot_config.serial_logging = false;
    boot_config.frame_buffer_logging = false;
    boot_config.frame_buffer.minimum_framebuffer_width = Some(3840);
    boot_config.frame_buffer.minimum_framebuffer_height = Some(2160);

    // Tạo file ảnh đĩa chuẩn BIOS (.img) gọn nhẹ (MBR + phân vùng FAT chứa kernel,
    // boot-stage-3/4, kernel-x86_64, boot.json), KHÔNG ramdisk.
    let bios_path = out_dir.join("bios.img");
    let mut bios_boot = bootloader::BiosBoot::new(&kernel);
    bios_boot.set_boot_config(&boot_config);
    bios_boot
        .create_disk_image(&bios_path)
        .unwrap();

    // Tạo file ảnh đĩa UEFI (.img) thuần túy (GPT + FAT ESP chứa BOOTX64.EFI,
    // kernel-x86_64 và boot.json), KHÔNG ramdisk, cùng BootConfig với ảnh BIOS.
    let hdd_uefi_path = out_dir.join("hdd_uefi.img");
    let mut uefi_boot = bootloader::UefiBoot::new(&kernel);
    uefi_boot.set_boot_config(&boot_config);
    uefi_boot
        .create_disk_image(&hdd_uefi_path)
        .expect("Could not create UEFI HDD image");

    let bios_bytes = std::fs::read(&bios_path).expect("Could not read bios.img");
    let uefi_bytes = std::fs::read(&hdd_uefi_path).expect("Could not read hdd_uefi.img");

    // LBA b: vị trí bắt đầu của Slot 1 (phân vùng FAT, offset 462) trong MBR của bios.img.
    // LBA n1: số sector của Slot 1 (offset 474) — Slot 2 phải bắt đầu ngay sau Slot 1 (s2 == s1 + n1).
    let b = u32::from_le_bytes(bios_bytes[470..474].try_into().expect("bios.img quá ngắn")) as u64;
    let s1 = u32::from_le_bytes(bios_bytes[454..458].try_into().expect("bios.img quá ngắn"));
    let n1 = u32::from_le_bytes(bios_bytes[458..462].try_into().expect("bios.img quá ngắn"));
    assert_eq!(
        b as u32,
        s1.saturating_add(n1),
        "MBR Slot 2 start phải bằng Slot 1 start + Slot 1 sectors (s2 == s1 + n1)"
    );

    // Trích xuất phân vùng FAT từ cả hai ảnh theo MBR Slot 1.
    let bios_fat =
        read_bios_fat_partition(&bios_bytes).expect("Could not extract FAT partition from bios.img");
    let uefi_fat = iso::read_uefi_fat_esp(&uefi_bytes).expect("Could not extract FAT ESP from hdd_uefi.img");

    // Gộp hai phân vùng FAT thành một: có cả tệp BIOS (boot-stage-3/4, kernel-x86_64) lẫn UEFI
    // (efi/boot/bootx64.efi). min_clusters = 4096 để luôn sinh FAT16 (không rơi vào FAT12).
    let merged_fat = iso::merge_fat_images(uefi_fat, bios_fat, 4096)
        .expect("Could not merge FAT images");
    assert_eq!(
        merged_fat.len() % 512,
        0,
        "merged_fat phải là bội số của 512 byte"
    );
    assert!(
        iso::verify_merged_fat_contents(&merged_fat),
        "Phân vùng FAT gộp thiếu tệp bắt buộc (efi/boot/bootx64.efi, kernel-x86_64, boot-stage-3/4)"
    );

    // Ghép dual_hdd.img: giữ phần đầu của bios.img từ LBA 0 đến hết Slot 0 (0..b*512),
    // rồi nối phân vùng FAT đã gộp vào LBA b.
    let mut dual = bios_bytes[..(b as usize) * 512].to_vec();
    dual.extend_from_slice(&merged_fat);
    assert!(
        dual.len() <= 64 * 1024 * 1024,
        "dual_hdd.img vượt quá 64 MiB"
    );

    // Cập nhật MBR Slot 1 (offset 462..478): loại 0x0E (FAT16 LBA, nhất quán với BPB FAT16
    // do build_compact_fat_esp sinh ra), start LBA = b, số sector = merged_fat.len() / 512.
    dual[466] = 0x0e;
    dual[463..466].copy_from_slice(&[0xfe, 0xff, 0xff]); // CHS start
    dual[467..470].copy_from_slice(&[0xfe, 0xff, 0xff]); // CHS end
    put32(&mut dual, 470, b as u32);
    put32(&mut dual, 474, (merged_fat.len() / 512) as u32);

    // Cập nhật HiddenSectors (BPB offset +28..+32) của phân vùng FAT tại LBA b.
    let fat_offset = (b as usize) * 512;
    put32(&mut dual, fat_offset + 28, b as u32);
    let fat = &dual[fat_offset..];
    // Nếu là FAT32, cập nhật đồng bộ cả Backup Boot Sector (tại sector chỉ định ở
    // offset +50, thường là sector +6 tính từ đầu phân vùng).
    if &fat[82..90] == b"FAT32   " {
        let backup_sector = u16::from_le_bytes([fat[50], fat[51]]) as usize;
        put32(&mut dual, fat_offset + backup_sector * 512 + 28, b as u32);
    }

    let dual_path = out_dir.join("dual_hdd.img");
    std::fs::write(&dual_path, &dual).expect("Could not write dual_hdd.img");

    // Đóng gói dual_hdd.img (thay vì bios.img) vào ramdisk kèm header ESSETUP1 + CRC32
    // cho bản ISO cài đặt / cài đặt lên ổ cứng.
    let crc = crc32(&dual);
    let mut ramdisk = vec![0u8; 512 + dual.len()];
    ramdisk[..8].copy_from_slice(b"ESSETUP1");
    ramdisk[8..12].copy_from_slice(&(dual.len() as u32).to_le_bytes());
    ramdisk[12..16].copy_from_slice(&crc.to_le_bytes());
    ramdisk[512..].copy_from_slice(&dual);
    let ramdisk_path = out_dir.join("installer.ramdisk");
    std::fs::write(&ramdisk_path, &ramdisk).expect("Could not write installer ramdisk");

    // Ảnh đĩa BIOS kèm installer ramdisk cho ISO
    let iso_bios_path = out_dir.join("iso_bios.img");
    let mut iso_boot = bootloader::BiosBoot::new(&kernel);
    iso_boot.set_boot_config(&boot_config);
    iso_boot.set_ramdisk(&ramdisk_path);
    iso_boot
        .create_disk_image(&iso_bios_path)
        .expect("Could not create ISO BIOS image with installer ramdisk");

    // Ảnh đĩa UEFI (GPT + FAT ESP chứa \EFI\BOOT\BOOTX64.EFI, kernel và ramdisk) cho ISO
    let iso_uefi_path = out_dir.join("iso_uefi.img");
    let mut uefi_boot = bootloader::UefiBoot::new(&kernel);
    uefi_boot.set_boot_config(&boot_config);
    uefi_boot.set_ramdisk(&ramdisk_path);
    uefi_boot
        .create_disk_image(&iso_uefi_path)
        .expect("Could not create ISO UEFI image with installer ramdisk");

    // Truyền đường dẫn file ảnh đĩa sang cho src/main.rs
    println!("cargo:rustc-env=BIOS_IMAGE={}", dual_path.display());
    println!("cargo:rustc-env=UEFI_IMAGE={}", iso_uefi_path.display());

    let iso_path = out_dir.join("easyos.iso");
    iso::create_dual_boot(
        &iso_bios_path,
        &iso_uefi_path,
        &PathBuf::from("tools/iso_boot"),
        &iso_path,
    )
    .expect("Could not create bootable ISO");
    println!("cargo:rustc-env=ISO_IMAGE={}", iso_path.display());
    if std::env::var("EASYOS_EXPORT_ISO").as_deref() != Ok("0") {
        let directory = std::env::var_os("EASYOS_EXPORT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"D:\SOFT\ISO\Easy OS"));
        let exported = iso::export_versioned(&iso_path, &directory).expect(
            "Could not export ISO. Check destination permissions or set EASYOS_EXPORT_DIR.",
        );
        println!("cargo:warning=Created {}", exported.display());
        println!("cargo:rustc-env=EXPORTED_ISO={}", exported.display());
    }
}
