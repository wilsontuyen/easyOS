//! Small, bounded ACPI table parser for the VM power controls we support.
//! This is not an AML interpreter: only a literal Name(_S5_, Package(...)) is supported.

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Controls {
    pub pm1a: u16,
    pub pm1b: u16,
    pub sleep_a: u16,
    pub sleep_b: u16,
    pub smi_port: u16,
    pub acpi_enable: u8,
    pub reset_port: u16,
    pub reset_value: u8,
}

pub fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

pub fn u64_at(data: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        data.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

pub fn checksum(data: &[u8]) -> bool {
    data.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) == 0
}

fn io_address(data: &[u8], offset: usize, width: u8) -> Option<u16> {
    if *data.get(offset)? != 1 || *data.get(offset + 1)? != width || *data.get(offset + 2)? != 0 {
        return None;
    }
    let address = u64_at(data, offset + 4)?;
    if address == 0 {
        return None;
    }
    u16::try_from(address).ok()
}

pub fn fadt(data: &[u8]) -> Option<(Controls, u64)> {
    if data.get(..4)? != b"FACP" || data.len() < 116 || !checksum(data) {
        return None;
    }
    let flags = u32_at(data, 112)?;
    let mut controls = Controls::default();
    // Hardware-reduced ACPI has different sleep registers and needs a separate implementation.
    if flags & (1 << 20) == 0 && data[89] >= 2 {
        controls.pm1a = io_address(data, 172, 16)
            .or_else(|| u16::try_from(u32_at(data, 64)?).ok())
            .unwrap_or(0);
        controls.pm1b = io_address(data, 184, 16)
            .or_else(|| u16::try_from(u32_at(data, 68)?).ok())
            .unwrap_or(0);
        controls.smi_port = u16::try_from(u32_at(data, 48)?).unwrap_or(0);
        controls.acpi_enable = data[52];
    }
    if flags & (1 << 10) != 0 {
        controls.reset_port = io_address(data, 116, 8).unwrap_or(0);
        controls.reset_value = data.get(128).copied().unwrap_or(0);
    }
    let dsdt = u64_at(data, 140)
        .filter(|address| *address != 0)
        .unwrap_or(u32_at(data, 40)? as u64);
    Some((controls, dsdt))
}

fn integer(data: &[u8], cursor: &mut usize) -> Option<u64> {
    let prefix = *data.get(*cursor)?;
    *cursor += 1;
    let width = match prefix {
        0 => return Some(0),
        1 => return Some(1),
        0x0A => 1,
        0x0B => 2,
        0x0C => 4,
        0x0E => 8,
        _ => return None,
    };
    let bytes = data.get(*cursor..*cursor + width)?;
    *cursor += width;
    Some(
        bytes
            .iter()
            .enumerate()
            .fold(0, |value, (i, byte)| value | ((*byte as u64) << (i * 8))),
    )
}

pub fn sleep_types(dsdt: &[u8]) -> Option<(u16, u16)> {
    if dsdt.get(..4)? != b"DSDT" || !checksum(dsdt) {
        return None;
    }
    aml_sleep_types(dsdt.get(36..)?)
}

/// Scan raw AML for a literal Name(_S5_, Package(...)); shared by DSDT and SSDT.
pub fn aml_sleep_types(aml: &[u8]) -> Option<(u16, u16)> {
    for i in 1..aml.len().saturating_sub(5) {
        if aml.get(i..i + 4) != Some(&b"_S5_"[..]) {
            continue;
        }
        let name_op = aml[i - 1] == 0x08 || (i >= 2 && aml[i - 2] == 0x08 && aml[i - 1] == b'\\');
        if !name_op || aml[i + 4] != 0x12 {
            continue;
        }
        let start = i + 5;
        let lead = *aml.get(start)?;
        let following = (lead >> 6) as usize;
        let mut length = if following == 0 {
            (lead & 0x3f) as usize
        } else {
            (lead & 0x0f) as usize
        };
        for j in 0..following {
            length |= (*aml.get(start + 1 + j)? as usize) << (4 + j * 8);
        }
        let end = start.checked_add(length)?;
        let package = aml.get(..end)?;
        let mut cursor = start + 1 + following;
        if *package.get(cursor)? < 2 {
            continue;
        }
        cursor += 1;
        let a = integer(package, &mut cursor)?;
        let b = integer(package, &mut cursor)?;
        if a <= 7 && b <= 7 {
            return Some(((a as u16) << 10, (b as u16) << 10));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn table(signature: &[u8; 4], len: usize) -> Vec<u8> {
        let mut data = vec![0; len];
        data[..4].copy_from_slice(signature);
        data[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        data
    }
    fn seal(data: &mut [u8]) {
        data[9] = 0;
        data[9] = 0u8.wrapping_sub(data.iter().fold(0u8, |a, b| a.wrapping_add(*b)));
    }
    #[test]
    fn literal_sleep_packages_and_bounds() {
        for body in [
            &b"\x08_S5_\x12\x06\x04\x0A\x05\x00\x00"[..],
            &b"\x08\\_S5_\x12\x07\x02\x0B\x03\x00\x0A\x04"[..],
        ] {
            let mut dsdt = table(b"DSDT", 36);
            dsdt.extend_from_slice(body);
            seal(&mut dsdt);
            assert!(sleep_types(&dsdt).is_some());
            for len in 0..dsdt.len() {
                let _ = sleep_types(&dsdt[..len]);
            }
            dsdt[9] ^= 1;
            assert_eq!(sleep_types(&dsdt), None);
        }
    }
    #[test]
    fn ssdt_body_sleep_package() {
        let body = &b"\x08\\_S5_\x12\x06\x04\x0A\x05\x00\x00"[..];
        assert_eq!(aml_sleep_types(body), Some((5 << 10, 0)));
        assert_eq!(aml_sleep_types(&body[..body.len() - 1]), None);
    }

    #[test]
    fn rejects_non_names_and_invalid_sleep_type() {
        for body in [
            &b"xxx_S5_\x12\x05\x02\x0A\x05\x00"[..],
            &b"\x08_S5_\x12\x05\x02\x0A\x08\x00"[..],
            &b"\x08_S5_\x12\x3F\x02\x00\x00"[..],
        ] {
            let mut dsdt = table(b"DSDT", 36);
            dsdt.extend_from_slice(body);
            seal(&mut dsdt);
            assert_eq!(sleep_types(&dsdt), None);
        }
    }
    #[test]
    fn legacy_fadt_and_reset_register() {
        let mut data = table(b"FACP", 244);
        data[64..68].copy_from_slice(&0x604u32.to_le_bytes());
        data[89] = 2;
        data[112..116].copy_from_slice(&(1u32 << 10).to_le_bytes());
        data[116] = 1;
        data[117] = 8;
        data[120..128].copy_from_slice(&0xcf9u64.to_le_bytes());
        data[128] = 6;
        seal(&mut data);
        let (cfg, _) = fadt(&data).unwrap();
        assert_eq!(cfg.pm1a, 0x604);
        assert_eq!(cfg.reset_port, 0xcf9);
        data[112..116].copy_from_slice(&(1u32 << 20).to_le_bytes());
        seal(&mut data);
        assert_eq!(fadt(&data).unwrap().0.pm1a, 0);
        data[9] ^= 1;
        assert!(fadt(&data).is_none());
    }
}
