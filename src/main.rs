use std::process::Command;

fn main() {
    let bios_image = env!("BIOS_IMAGE");

    println!("Dang khoi dong QEMU voi file anh dia: {}", bios_image);
    println!("[MEO] Nhan 'Ctrl + Alt + G' trong cua so QEMU de khoa chuot (Grab) hoac nha chuot!");

    let qemu = if std::path::Path::new(r"C:\Program Files\qemu\qemu-system-x86_64.exe").exists() {
        r"C:\Program Files\qemu\qemu-system-x86_64.exe"
    } else {
        "qemu-system-x86_64"
    };

    let mut cmd = Command::new(qemu);
    cmd.arg("-drive")
        .arg(format!("format=raw,file={}", bios_image))
        .arg("-serial")
        .arg("stdio")
        .arg("-m")
        .arg("256M")
        .arg("-vga")
        .arg("std");

    let mut child = cmd.spawn().expect(
        "Khong tim thay qemu-system-x86_64. Hay dam bao ban da cai QEMU va them C:\\Program Files\\qemu vao PATH!"
    );
    child.wait().unwrap();
}