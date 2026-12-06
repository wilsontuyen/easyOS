#[path = "../kernel/src/text.rs"]
mod text;
#[path = "../kernel/src/discovery.rs"]
mod discovery;
#[path = "../kernel/src/netwire.rs"]
mod netwire;
#[path = "../kernel/src/smb.rs"]
mod smb;
#[path = "../kernel/src/timestamp.rs"]
mod timestamp;

use smb::*;

fn security_field(message: &[u8], offset: usize) -> &[u8] {
    let len = u16::from_le_bytes(message[offset..offset + 2].try_into().unwrap()) as usize;
    let pos = u32::from_le_bytes(message[offset + 4..offset + 8].try_into().unwrap()) as usize;
    &message[pos..pos + len]
}

#[test]
fn unicode_ntlmv2_proof_and_mic_match_independent_windows_crypto_vector() {
    let mut raw = [0u8; 64];
    raw[..8].copy_from_slice(b"NTLMSSP\0");
    raw[8..12].copy_from_slice(&2u32.to_le_bytes());
    raw[20..24].copy_from_slice(&0xa0888205u32.to_le_bytes());
    raw[24..32].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    raw[40..42].copy_from_slice(&16u16.to_le_bytes());
    raw[44..48].copy_from_slice(&48u32.to_le_bytes());
    raw[48..52].copy_from_slice(&[7, 0, 8, 0]);
    raw[52..60].copy_from_slice(&123456789u64.to_le_bytes());
    let challenge = parse_ntlm_challenge(&raw).unwrap();
    let mut out = [0u8; 2100];
    let (len, key) = build_spnego_ntlm_auth(
        &challenge,
        "Máy".as_bytes(),
        "Tuyến".as_bytes(),
        "MậtKhẩu!@".as_bytes(),
        false,
        [9; 8],
        &mut out,
    );
    let start = out[..len]
        .windows(8)
        .position(|w| w == b"NTLMSSP\0")
        .unwrap();
    let message = &out[start..len];
    let utf16 = |s: &str| {
        s.encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    assert_eq!(security_field(message, 28), utf16("Máy"));
    assert_eq!(security_field(message, 36), utf16("Tuyến"));
    // Derived independently using Windows CryptoAPI MD4, then Python HMAC-MD5.
    let response_key = [
        0xa8, 0xf7, 0xfc, 0x71, 0xfb, 0xdd, 0xdf, 0x85, 0xee, 0x38, 0x8d, 0x46, 0x68, 0xb4, 0x4f,
        0xab,
    ];
    let response = security_field(message, 20);
    let proof = hmac_md5_slices(&response_key, &[&raw[24..32], &response[16..]]);
    assert_eq!(&response[..16], &proof);
    assert_eq!(key, hmac_md5_slices(&response_key, &[&proof]));
    let mut negotiate = [0; 96];
    let n = build_spnego_ntlm_negotiate(&mut negotiate);
    let pos = negotiate[..n]
        .windows(8)
        .position(|w| w == b"NTLMSSP\0")
        .unwrap();
    let mut zero = message.to_vec();
    zero[72..88].fill(0);
    assert_eq!(
        &message[72..88],
        &hmac_md5_slices(&key, &[&negotiate[pos..n], &raw, &zero])
    );
    for length in 0..64 {
        assert!(parse_ntlm_challenge(&raw[..length]).is_none());
    }
    let mut malformed = raw;
    malformed[50] = 255;
    assert!(parse_ntlm_challenge(&malformed).is_none());
}

#[test]
fn spnego_parser_excludes_fields_after_the_challenge_token() {
    let mut raw = [0u8; 48];
    raw[..8].copy_from_slice(b"NTLMSSP\0");
    raw[8..12].copy_from_slice(&2u32.to_le_bytes());
    let mut spnego = vec![0xa1, 60, 0x30, 58, 0xa2, 50, 0x04, 48];
    spnego.extend_from_slice(&raw);
    spnego.extend_from_slice(&[0xa3, 4, 4, 2, 1, 2]);
    let challenge = parse_ntlm_challenge(&spnego).unwrap();
    assert_eq!(challenge.raw_len, 48);
    assert_eq!(&challenge.raw[..48], &raw);
}

#[test]
fn crypto_vectors_md4_md5_hmac_sha256() {
    // RFC 1320 MD4("") and MD4("abc")
    assert_eq!(
        md4(b""),
        [
            0x31, 0xd6, 0xcf, 0xe0, 0xd1, 0x6a, 0xe9, 0x31, 0xb7, 0x3c, 0x59, 0xd7, 0xe0, 0xc0,
            0x89, 0xc0
        ]
    );
    assert_eq!(
        md4(b"abc"),
        [
            0xa4, 0x48, 0x01, 0x7a, 0xaf, 0x21, 0xd8, 0x52, 0x5f, 0xc1, 0x0a, 0xe8, 0x7a, 0xa6,
            0x72, 0x9d
        ]
    );
    // RFC 1321 MD5("abc")
    assert_eq!(
        md5(b"abc"),
        [
            0x90, 0x01, 0x50, 0x98, 0x3c, 0xd2, 0x4f, 0xb0, 0xd6, 0x96, 0x3f, 0x7d, 0x28, 0xe1,
            0x7f, 0x72
        ]
    );
    // RFC 2202 HMAC-MD5("Jefe", "what do ya want for nothing?")
    assert_eq!(
        hmac_md5_slices(b"Jefe", &[b"what do ya want ", b"for nothing?"]),
        [
            0x75, 0x0c, 0x78, 0x3e, 0x6a, 0xb0, 0xb5, 0x03, 0xea, 0xa8, 0x6e, 0x31, 0x0a, 0x5d,
            0xb7, 0x38
        ]
    );
    // RFC 4231 Test Case 2 HMAC-SHA256("Jefe", "what do ya want for nothing?")
    assert_eq!(
        hmac_sha256(b"Jefe", b"what do ya want for nothing?"),
        [
            0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
            0x75, 0xc7, 0x5a, 0x00, 0x3f, 0x08, 0x9d, 0x27, 0x39, 0x83, 0x9d, 0xec, 0x58, 0xb9,
            0x64, 0xec, 0x38, 0x43
        ]
    );
}

#[test]
fn parses_ndr_netr_share_enum_and_filters_admin_shares() {
    let mut stub = Vec::new();
    // Level=1, Switch=1, ContainerPtr, EntriesRead=3, BufferPtr, MaxCount=3
    for v in [1u32, 1, 0x20000, 3, 0x20004, 3] {
        stub.extend_from_slice(&v.to_le_bytes());
    }
    // 3 entries: ("IPC$", STYPE_IPC|HIDDEN), ("SharedDocs", STYPE_DISKTREE), ("HPLaser", STYPE_PRINTQ)
    for (np, stype, rp) in [
        (0x20008u32, 0x8000_0003u32, 0x2000cu32),
        (0x20010, 0x0000_0000, 0x20014),
        (0x20018, 0x0000_0001, 0),
    ] {
        stub.extend_from_slice(&np.to_le_bytes());
        stub.extend_from_slice(&stype.to_le_bytes());
        stub.extend_from_slice(&rp.to_le_bytes());
    }
    let push_wstr = |buf: &mut Vec<u8>, s: &str| {
        let len = (s.len() + 1) as u32;
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&len.to_le_bytes());
        for b in s.bytes() {
            buf.push(b);
            buf.push(0);
        }
        buf.extend_from_slice(&[0, 0]);
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
    };
    push_wstr(&mut stub, "IPC$");
    push_wstr(&mut stub, "Remote IPC");
    push_wstr(&mut stub, "SharedDocs");
    push_wstr(&mut stub, "Public Folder");
    push_wstr(&mut stub, "HPLaser");

    let mut shares = [ShareEntry::EMPTY; MAX_SHARES];
    let count = parse_netr_share_enum_stub(&stub, &mut shares).unwrap();
    assert_eq!(count, 2);
    assert_eq!(shares[0].name_str(), "SharedDocs");
    assert_eq!(shares[0].remark_str(), "Public Folder");
    assert_eq!(shares[0].kind, ShareKind::Folder);
    assert_eq!(shares[1].name_str(), "HPLaser");
    assert_eq!(shares[1].kind, ShareKind::Printer);
}

#[test]
fn parses_smb2_directory_entries_and_sorts_folders_first() {
    let mut buf = Vec::new();
    let push_entry = |b: &mut Vec<u8>, next_rel: bool, name: &str, is_dir: bool, size: u64| {
        let start = b.len();
        let raw_len = 64 + name.len() * 2;
        let pad = (8 - (raw_len % 8)) % 8;
        let total = if next_rel { raw_len + pad } else { 0 };
        b.extend_from_slice(&(total as u32).to_le_bytes());
        b.extend_from_slice(&[0u8; 36]);
        b.extend_from_slice(&size.to_le_bytes()); // EndOfFile at 40
        b.extend_from_slice(&[0u8; 8]);
        let attrs: u32 = if is_dir { 0x10 } else { 0x20 };
        b.extend_from_slice(&attrs.to_le_bytes()); // FileAttributes at 56
        b.extend_from_slice(&((name.len() * 2) as u32).to_le_bytes()); // FileNameLength at 60
        for ch in name.bytes() {
            b.push(ch);
            b.push(0);
        }
        if next_rel {
            b.resize(start + total, 0);
        }
    };
    push_entry(&mut buf, true, ".", true, 0);
    push_entry(&mut buf, true, "notes.txt", false, 128);
    push_entry(&mut buf, false, "Photos", true, 0);

    let mut entries = [RemoteDirEntry::EMPTY; MAX_REMOTE_ENTRIES];
    let count = parse_file_directory_info(&buf, &mut entries);
    assert_eq!(count, 2);
    assert_eq!(entries[0].name_str(), "Photos");
    assert!(entries[0].is_dir);
    assert_eq!(entries[1].name_str(), "notes.txt");
    assert!(!entries[1].is_dir);
    assert_eq!(entries[1].size, 128);
}

#[test]
fn parses_smb2_filetime_attributes_and_fs_size_info() {
    // 2026-12-07 00:00:00 UTC -> Unix 1_796_601_600 -> FILETIME
    let unix_ts = 1_796_601_600u64;
    let ft = 116_444_736_000_000_000u64 + unix_ts * 10_000_000;
    assert_eq!(filetime_to_unix(ft), unix_ts);
    assert_eq!(filetime_to_unix(0), 0);

    let mut buf = vec![0u8; 64 + 16];
    buf[8..16].copy_from_slice(&ft.to_le_bytes()); // CreationTime
    buf[16..24].copy_from_slice(&(ft + 600_000_000).to_le_bytes()); // +60s
    buf[24..32].copy_from_slice(&(ft + 120_000_000).to_le_bytes()); // +12s
    buf[40..48].copy_from_slice(&4096u64.to_le_bytes()); // EndOfFile
    buf[48..56].copy_from_slice(&8192u64.to_le_bytes()); // AllocationSize
    buf[56..60].copy_from_slice(&0x23u32.to_le_bytes()); // ARCHIVE | HIDDEN | READONLY
    buf[60..64].copy_from_slice(&16u32.to_le_bytes()); // "spec.txt"
    for (i, ch) in b"spec.txt".iter().enumerate() {
        buf[64 + i * 2] = *ch;
    }
    let mut entries = [RemoteDirEntry::EMPTY; MAX_REMOTE_ENTRIES];
    assert_eq!(parse_file_directory_info(&buf, &mut entries), 1);
    assert_eq!(entries[0].name_str(), "spec.txt");
    assert!(entries[0].readonly);
    assert!(entries[0].hidden);
    assert_eq!(entries[0].size, 4096);
    assert_eq!(entries[0].alloc_size, 8192);
    assert_eq!(entries[0].created, unix_ts);
    assert_eq!(entries[0].accessed, unix_ts + 60);
    assert_eq!(entries[0].modified, unix_ts + 12);

    let mut fs_buf = [0u8; 24];
    fs_buf[0..8].copy_from_slice(&10_000u64.to_le_bytes()); // TotalAllocationUnits
    fs_buf[8..16].copy_from_slice(&6_000u64.to_le_bytes()); // AvailableAllocationUnits
    fs_buf[16..20].copy_from_slice(&8u32.to_le_bytes()); // 8 sectors / unit
    fs_buf[20..24].copy_from_slice(&512u32.to_le_bytes()); // 512 B / sector
    let info = parse_file_fs_size_info(&fs_buf, unix_ts).unwrap();
    assert_eq!(info.unit_bytes, 4096);
    assert_eq!(info.total_bytes, 40_960_000);
    assert_eq!(info.free_bytes, 24_576_000);
    assert_eq!(info.used_bytes, 16_384_000);
    assert_eq!(info.created, unix_ts);
}

#[test]
fn spnego_ntlm_roundtrip_smoke() {
    let mut neg = [0u8; 96];
    let n = build_spnego_ntlm_negotiate(&mut neg);
    assert!(neg[..n].windows(8).any(|w| w == b"NTLMSSP\0"));

    // Synthetic Type 2 challenge blob
    let mut chal_blob = [0u8; 64];
    chal_blob[0..8].copy_from_slice(b"NTLMSSP\0");
    chal_blob[8..12].copy_from_slice(&2u32.to_le_bytes());
    chal_blob[20..24].copy_from_slice(&0x0002_8205u32.to_le_bytes());
    chal_blob[24..32].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let chal = parse_ntlm_challenge(&chal_blob).unwrap();
    assert_eq!(chal.server_challenge, [1, 2, 3, 4, 5, 6, 7, 8]);

    let mut auth = [0u8; 512];
    let (alen, key) = build_spnego_ntlm_auth(
        &chal,
        b"WORKGROUP",
        b"Tuyen",
        b"secret",
        false,
        [9; 8],
        &mut auth,
    );
    assert!(alen > 64);
    assert_ne!(key, [0; 16]);
    assert!(auth[..alen].windows(8).any(|w| w == b"NTLMSSP\0"));
}
