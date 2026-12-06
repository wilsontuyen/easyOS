use std::path::PathBuf;
#[path = "build_support/iso.rs"]
mod iso;

fn main() {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let kernel = PathBuf::from(std::env::var_os("CARGO_BIN_FILE_KERNEL_kernel").unwrap());
    println!("cargo:rerun-if-env-changed=EASYOS_EXPORT_ISO");
    println!("cargo:rerun-if-env-changed=EASYOS_EXPORT_DIR");
    println!("cargo:rerun-if-changed={}", kernel.display());
    println!("cargo:rerun-if-changed=build_support/iso.rs");
    println!("cargo:rerun-if-changed=tools/iso_boot");
    // This path intentionally never exists: every explicit build exports a new version,
    // including builds where the kernel itself is already cached.
    println!(
        "cargo:rerun-if-changed={}",
        out_dir.join("always-export-iso").display()
    );

    // Tạo file ảnh đĩa chuẩn BIOS (.img)
    let bios_path = out_dir.join("bios.img");
    bootloader::BiosBoot::new(&kernel)
        .create_disk_image(&bios_path)
        .unwrap();

    // Truyền đường dẫn file ảnh đĩa sang cho src/main.rs
    println!("cargo:rustc-env=BIOS_IMAGE={}", bios_path.display());
    let iso_path = out_dir.join("easyos.iso");
    iso::create(&bios_path, &PathBuf::from("tools/iso_boot"), &iso_path)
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
