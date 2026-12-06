#[path = "../kernel/src/ahci_identify.rs"]
mod ahci_identify;
#[path = "../kernel/src/block.rs"]
mod block;
fn word(b: &mut block::Sector, n: usize, value: u16) {
    b[n * 2..n * 2 + 2].copy_from_slice(&value.to_le_bytes());
}
fn fixture() -> block::Sector {
    let mut b = [0; 512];
    word(&mut b, 49, 1 << 9);
    word(&mut b, 83, 0x4400);
    // Capacity beyond LBA28 must remain intact (large SATA disks).
    word(&mut b, 102, 1);
    b
}
#[test]
fn accepts_512e_and_large_lba48_capacity() {
    let mut b = fixture();
    word(&mut b, 106, 0x6003); // 8 physical sectors per 512-byte logical sector
    assert_eq!(ahci_identify::decode(&b).unwrap().sectors, 1u64 << 32);
    word(&mut b, 106, 0x5000);
    word(&mut b, 117, 256); // explicitly reported logical sector size = 512
    assert!(ahci_identify::decode(&b).is_ok());
}
#[test]
fn refuses_4kn_and_invalid_capabilities_or_capacity() {
    let mut b = fixture();
    word(&mut b, 106, 0x5000);
    word(&mut b, 117, 2048);
    assert!(ahci_identify::decode(&b).err().unwrap().contains("4Kn"));
    b = fixture();
    word(&mut b, 83, 0x0400);
    assert!(ahci_identify::decode(&b).is_err());
    b = fixture();
    word(&mut b, 49, 0);
    assert!(ahci_identify::decode(&b).is_err());
    b = fixture();
    word(&mut b, 102, 0);
    assert!(ahci_identify::decode(&b).is_err());
    b = fixture();
    word(&mut b, 103, 2);
    assert!(ahci_identify::decode(&b).is_err());
}
#[test]
fn decodes_word_swapped_model_and_serial() {
    let mut b = fixture();
    word(&mut b, 27, 0x5341);
    word(&mut b, 28, 0x5441); // SATA
    word(&mut b, 10, 0x3132);
    word(&mut b, 11, 0x007f);
    let id = ahci_identify::decode(&b).unwrap();
    assert_eq!(&id.model[..4], b"SATA");
    assert_eq!(&id.serial[..4], b"12  ");
}
