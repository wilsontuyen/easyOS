use std::process::Command;

fn main() {
    let bios_image = env!("BIOS_IMAGE");

    println!("Dang khoi dong QEMU voi file anh dia: {}", bios_image);
    println!("[MEO] Nhan 'Ctrl + Alt + G' trong cua so QEMU de khoa chuot (Grab) hoac nha chuot!");

    let qemu = if std::path::Path::new(r"qemu\qemu-system-x86_64.exe").exists() {
        r"qemu\qemu-system-x86_64.exe"
    } else if std::path::Path::new(r"C:\Program Files\qemu\qemu-system-x86_64.exe").exists() {
        r"C:\Program Files\qemu\qemu-system-x86_64.exe"
    } else {
        "qemu-system-x86_64"
    };

    std::fs::create_dir_all("Logs").expect("Khong tao duoc thu muc Logs");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let serial_log = std::env::current_dir()
        .unwrap()
        .join(format!("Logs/serial-{stamp}.log"));
    println!(
        "Log kernel (van con sau Restart/Shutdown): {}",
        serial_log.display()
    );

    let mut cmd = Command::new(qemu);
    // NAT supports DHCP; a TAP/bridge netdev can be supplied for LAN discovery.
    let netdev = std::env::var("EASYOS_NETDEV").unwrap_or_else(|_| "user,id=lan".into());
    cmd.arg("-netdev")
        .arg(netdev)
        .arg("-device")
        .arg("pcnet,netdev=lan");
    cmd.arg("-drive")
        .arg(format!("format=raw,file={}", bios_image))
        .arg("-serial")
        .arg(format!("file:{}", serial_log.display()))
        .arg("-m")
        .arg("256M")
        .arg("-vga")
        .arg("std");

    let mut child = cmd.spawn().expect(
        "Khong tim thay qemu-system-x86_64. Hay dam bao ban da cai QEMU va them C:\\Program Files\\qemu vao PATH!"
    );
    let status = child.wait().unwrap();
    println!("QEMU ket thuc: {status}. Log: {}", serial_log.display());
}
