//! Small, bounded ACPI table parser for the VM power controls we support.
//! This is not an AML interpreter: it scans raw AML bytes for a literal
//! Name(_S5_, Package/VarPackage(...)) or a Method(_S5_, ...)
//! { Return (Package/VarPackage (...) { SLP_TYPa, SLP_TYPb }) } found in DSDT/SSDT.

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
    // X_PM1a_CNT_BLK / X_PM1b_CNT_BLK (FACP o offset 172/184) co the bao
    // bit_width la 16 hoac 32: chap nhan ca hai truoc khi fallback ve
    // PM1a_CNT_BLK / PM1b_CNT_BLK 32-bit tai offset 64/68.
    if *data.get(offset)? != 1
        || (*data.get(offset + 1)? != width && *data.get(offset + 1)? != 32)
        || *data.get(offset + 2)? != 0
    {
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

/// Scan raw AML for `_S5_` sleep packages shared by DSDT and SSDT.
///
/// This is not an AML interpreter: only a literal `Name(_S5_, Package/VarPackage(...))`
/// or a `Method(_S5_, ...) { Return (Package/VarPackage (...) { SLP_TYPa, SLP_TYPb }) }`
/// is supported. Khong dung `?` de thoat khoi ham khi mot ung vien `_S5_` that bai:
/// moi ung vien chi bo qua minh neu parse that bai (`continue`), nhung toan bo
/// bang DSDT/SSDT luon duoc quet den cuoi.
pub fn aml_sleep_types(aml: &[u8]) -> Option<(u16, u16)> {
    for i in 1..aml.len().saturating_sub(5) {
        if aml.get(i..i + 4) != Some(&b"_S5_"[..]) {
            continue;
        }
        // _S5_ duoc dinh dang boi NameOp (0x08) hoac MethodOp (0x14 + PkgLength).
        let Some((is_method, pkg_value, pkg_start)) = aml_s5_op(aml, i) else {
            continue;
        };
        if !is_method {
            // Name(_S5_, Package(...)) / Name(_S5_, VarPackage(...))
            if let Some(pair) = sleep_package_pair(aml, i + 4) {
                return Some(pair);
            }
            continue;
        }
        // Method (_S5_, ...) { Return (Package/VarPackage (...)) }: quet thanh phan
        // cua method tim ReturnOp (0xA4) ke toi mot goi Package/VarPackage hop le.
        let body_start = i + 4;
        let Some(raw_end) = pkg_start.checked_add(pkg_value) else {
            continue;
        };
        let body_end = raw_end.min(aml.len());
        let mut j = body_start;
        while j < body_end {
            if aml.get(j) == Some(&0xA4) {
                let Some(ret_op) = j.checked_add(1) else {
                    continue;
                };
                if let Some(pair) = sleep_package_pair(aml, ret_op) {
                    return Some(pair);
                }
            }
            j += 1;
        }
        continue;
    }
    None
}

/// Kiem tra `_S5_` tai vi tri `i` co dung truoc bo bang NameOp hay MethodOp khong.
/// Tra (la_method, gia_tri_PkgLength, vi_tri_bat_dau_NameString) hoac None.
fn aml_s5_op(aml: &[u8], i: usize) -> Option<(bool, usize, usize)> {
    // NameOp: 0x08 [_S5_] hoac 0x08 <'\'> [_S5_]
    if aml.get(i - 1) == Some(&0x08) {
        return Some((false, 0, i - 1));
    }
    if i >= 2 && aml.get(i - 2) == Some(&0x08) && aml.get(i - 1) == Some(&b'\\') {
        return Some((false, 0, i - 2));
    }
    // MethodOp: 0x14 <PkgLength: 1-4 byte> [_S5_]  (0x14 o khoang 2-5 byte truoc _S5_)
    let mut p = i.saturating_sub(5);
    while p < i - 1 {
        if aml.get(p) == Some(&0x14) {
            let pkg_start = p.checked_add(1)?;
            let lead = *aml.get(pkg_start)?;
            let nfollow = ((lead >> 6) as usize).min(3);
            let mut pkg_value = if nfollow == 0 {
                (lead & 0x3F) as usize
            } else {
                (lead & 0x0F) as usize
            };
            for j in 0..nfollow {
                pkg_value |= (*aml.get(pkg_start.checked_add(1 + j)?)? as usize) << (4 + j * 8);
            }
            let name_start = pkg_start.checked_add(1).and_then(|s| s.checked_add(nfollow))?;
            // NameString bat dau bang _S5_ tai i, hoac co mot ky tu root giua.
            if name_start == i {
                return Some((true, pkg_value, pkg_start));
            }
            if name_start == i - 1
                && matches!(aml.get(i - 1), Some(b'\\') | Some(0x5A))
            {
                return Some((true, pkg_value, pkg_start));
            }
        }
        p += 1;
    }
    None
}

/// Trich cap (SLP_TYPa, SLP_TYPb) tu goi Package (0x12) / VarPackage (0x13)
/// tai vi tri `op` (chua opcode). Tra None neu opcode sai, do dai goi vuot
/// ngoai table, hoac mot trong hai gia tri ngu > 7.
fn sleep_package_pair(aml: &[u8], op: usize) -> Option<(u16, u16)> {
    let pkg_op = *aml.get(op)?;
    if pkg_op != 0x12 && pkg_op != 0x13 {
        return None;
    }
    let start = op.checked_add(1)?;
    let lead = *aml.get(start)?;
    let nfollow = ((lead >> 6) as usize).min(3);
    let mut length = if nfollow == 0 {
        (lead & 0x3F) as usize
    } else {
        (lead & 0x0F) as usize
    };
    for j in 0..nfollow {
        length |= (*aml.get(start.checked_add(1 + j)?)? as usize) << (4 + j * 8);
    }
    let end = start.checked_add(length)?;
    let _ = aml.get(..end)?; // goi bo phai nam toan bo trong table
    let mut cursor = start.checked_add(1).and_then(|s| s.checked_add(nfollow))?;
    // NumElements: PackageOp (0x12) la 1 byte thô; VarPackageOp (0x13) la TermArg
    // (tranh lech 1 byte neu BIOS thuc te ma hoa NumElements dang 0x0A 0x04).
    let count: u64 = if pkg_op == 0x12 {
        let c = *aml.get(cursor)?;
        cursor += 1;
        c as u64
    } else {
        integer(aml, &mut cursor)?
    };
    if count < 2 {
        return None;
    }
    let a = integer(aml, &mut cursor)?;
    let b = integer(aml, &mut cursor)?;
    if a <= 7 && b <= 7 {
        Some(((a as u16) << 10, (b as u16) << 10))
    } else {
        None
    }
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

    #[test]
    fn skips_bad_s5_candidate_before_valid_one() {
        let mut dsdt = table(b"DSDT", 36);
        dsdt.extend_from_slice(&[
            0x08, b'_', b'S', b'5', b'_', 0x12, 0x00, // ung vien loi: goi bo rong, parse that bai
            0x08, b'_', b'S', b'5', b'_', 0x12, 0x06, 0x04, 0x0A, 0x05, 0x00, 0x00, // hop le: (5, 0)
        ]);
        seal(&mut dsdt);
        assert_eq!(sleep_types(&dsdt), Some((5 << 10, 0)));
    }

    #[test]
    fn var_package_sleep_package() {
        // NumElements la TermArg (0x0A = 1 byte, gia tri 0x04) sau PkgLength 0x07.
        let body = &b"\x08_S5_\x13\x07\x0A\x04\x0A\x05\x00\x00"[..];
        let mut dsdt = table(b"DSDT", 36);
        dsdt.extend_from_slice(body);
        seal(&mut dsdt);
        assert_eq!(sleep_types(&dsdt), Some((5 << 10, 0)));
        assert_eq!(aml_sleep_types(&body[..body.len() - 1]), None);
    }

    #[test]
    fn method_sleep_return_package() {
        // Method (_S5_, 0, NotSerialized) { Return (Package () { 5, 0 }) }
        // PkgLength (0x0E = 14) tinh tu 0x14, co byte MethodFlags 0x00 sau _S5_.
        let body = &[
            0x14, 0x0E, b'_', b'S', b'5', b'_', 0x00, 0xA4, 0x12, 0x06, 0x04, 0x0A, 0x05, 0x00, 0x00,
        ];
        let mut dsdt = table(b"DSDT", 36);
        dsdt.extend_from_slice(body);
        seal(&mut dsdt);
        assert_eq!(sleep_types(&dsdt), Some((5 << 10, 0)));
        assert_eq!(aml_sleep_types(&body[..body.len() - 1]), None);
    }
}
