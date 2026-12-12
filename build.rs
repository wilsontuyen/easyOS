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

fn main() {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let kernel = PathBuf::from(std::env::var_os("CARGO_BIN_FILE_KERNEL_kernel").unwrap());
    println!("cargo:rerun-if-env-changed=EASYOS_EXPORT_ISO");
    println!("cargo:rerun-if-env-changed=EASYOS_EXPORT_DIR");
    println!("cargo:rerun-if-changed={}", kernel.display());
    println!("cargo:rerun-if-changed=build_support/iso.rs");
    println!("cargo:rerun-if-changed=tools/iso_boot");
    println!("cargo:rerun-if-changed=tools/fonts/JetBrainsMono-OFL.txt");
    // This path intentionally never exists: every explicit build exports a new version,
    // including builds where the kernel itself is already cached.
    println!(
        "cargo:rerun-if-changed={}",
        out_dir.join("always-export-iso").display()
    );

    // Tạo file ảnh đĩa chuẩn BIOS (.img) gọn nhẹ dùng cho boot trực tiếp và làm payload cài đặt
    let bios_path = out_dir.join("bios.img");
    bootloader::BiosBoot::new(&kernel)
        .create_disk_image(&bios_path)
        .unwrap();

    // Đóng gói bios.img vào ramdisk kèm header ESSETUP1 + CRC32 cho bản ISO cài đặt
    let bios_bytes = std::fs::read(&bios_path).expect("Could not read bios.img");
    let crc = crc32(&bios_bytes);
    let mut ramdisk = vec![0u8; 512 + bios_bytes.len()];
    ramdisk[..8].copy_from_slice(b"ESSETUP1");
    ramdisk[8..12].copy_from_slice(&(bios_bytes.len() as u32).to_le_bytes());
    ramdisk[12..16].copy_from_slice(&crc.to_le_bytes());
    ramdisk[512..].copy_from_slice(&bios_bytes);
    let ramdisk_path = out_dir.join("installer.ramdisk");
    std::fs::write(&ramdisk_path, &ramdisk).expect("Could not write installer ramdisk");

    // Ảnh đĩa BIOS kèm installer ramdisk cho ISO
    let iso_bios_path = out_dir.join("iso_bios.img");
    let mut iso_boot = bootloader::BiosBoot::new(&kernel);
    iso_boot.set_ramdisk(&ramdisk_path);
    iso_boot
        .create_disk_image(&iso_bios_path)
        .expect("Could not create ISO BIOS image with installer ramdisk");

    // Ảnh đĩa UEFI (GPT + FAT ESP chứa \EFI\BOOT\BOOTX64.EFI, kernel và ramdisk) cho ISO
    let iso_uefi_path = out_dir.join("iso_uefi.img");
    let mut boot_config = bootloader::BootConfig::default();
    boot_config.frame_buffer_logging = false;
    let mut uefi_boot = bootloader::UefiBoot::new(&kernel);
    uefi_boot.set_boot_config(&boot_config);
    uefi_boot.set_ramdisk(&ramdisk_path);
    uefi_boot
        .create_disk_image(&iso_uefi_path)
        .expect("Could not create ISO UEFI image with installer ramdisk");

    // Truyền đường dẫn file ảnh đĩa sang cho src/main.rs
    println!("cargo:rustc-env=BIOS_IMAGE={}", bios_path.display());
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
