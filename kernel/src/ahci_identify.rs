//! Validate IDENTIFY before exposing a disk through the 512-byte block interface.
use crate::block::Sector;

pub struct Identify {
    pub sectors: u64,
    pub model: [u8; 40],
    pub serial: [u8; 20],
}
pub fn decode(bytes: &Sector) -> Result<Identify, &'static str> {
    let word = |n: usize| u16::from_le_bytes([bytes[n * 2], bytes[n * 2 + 1]]);
    if word(49) & (1 << 9) == 0 || word(83) & 0xc400 != 0x4400 {
        return Err("AHCI: LBA48 required.");
    }
    if word(106) & 0xd000 == 0x5000 && (word(117) != 256 || word(118) != 0) {
        return Err("AHCI: only 512-byte logical sectors supported (4Kn excluded).");
    }
    let sectors = (0..4).fold(0u64, |n, i| n | ((word(100 + i) as u64) << (16 * i)));
    if sectors == 0 || sectors > 1u64 << 48 {
        return Err("AHCI: invalid disk capacity.");
    }
    let mut result = Identify {
        sectors,
        model: [0; 40],
        serial: [0; 20],
    };
    for (first, text) in [(27, &mut result.model[..]), (10, &mut result.serial[..])] {
        for (i, byte) in text.iter_mut().enumerate() {
            *byte = (word(first + i / 2) >> (if i % 2 == 0 { 8 } else { 0 })) as u8;
            if !byte.is_ascii_graphic() {
                *byte = b' ';
            }
        }
    }
    Ok(result)
}
