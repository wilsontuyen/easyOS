//! Minimal ISO 9660 + El Torito writer for the existing BIOS disk image.
//! GRUB4DOS chainloads BIOS.IMG without changing the kernel bootloader.
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const BLOCK: usize = 2048;

fn both16(data: &mut [u8], offset: usize, value: u16) {
    data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    data[offset + 2..offset + 4].copy_from_slice(&value.to_be_bytes());
}
fn both32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    data[offset + 4..offset + 8].copy_from_slice(&value.to_be_bytes());
}
fn descriptor(data: &mut [u8], kind: u8) {
    data[0] = kind;
    data[1..6].copy_from_slice(b"CD001");
    data[6] = 1;
}
fn field(data: &mut [u8], offset: usize, len: usize, value: &[u8]) {
    data[offset..offset + len].fill(b' ');
    data[offset..offset + value.len()].copy_from_slice(value);
}
fn record(name: &[u8], extent: u32, len: u32, directory: bool) -> Vec<u8> {
    let size = 33 + name.len() + usize::from(name.len() % 2 == 0);
    let mut data = vec![0; size];
    data[0] = size as u8;
    both32(&mut data, 2, extent);
    both32(&mut data, 10, len);
    // Reproducible ISO timestamps: 1970-01-01 00:00 UTC.
    data[18..25].copy_from_slice(&[70, 1, 1, 0, 0, 0, 0]);
    data[25] = if directory { 2 } else { 0 };
    both16(&mut data, 28, 1);
    data[32] = name.len() as u8;
    data[33..33 + name.len()].copy_from_slice(name);
    data
}

pub fn create(image: &Path, assets: &Path, output: &Path) -> io::Result<()> {
    let menu = b"default 0\ntimeout 0\ntitle Easy OS\nfind --set-root /BIOS.IMG\nmap --mem --heads=64 --sectors-per-track=32 /BIOS.IMG (hd0)\nmap --hook\nrootnoverify (hd0)\nchainloader (hd0)+1\nboot\n";
    let readme = b"Easy OS BIOS boot & installation CD\r\n\r\nUse Legacy BIOS (UEFI off), x86-64 CPU with PAE/NX.\r\nVirtualBox: Other/Unknown (64-bit), Long Mode and PAE/NX enabled.\r\nOpen 'Easy OS Setup' on the desktop or System Menu to partition and install Easy OS (FAT32) onto an IDE or SATA/AHCI disk (512-byte logical sectors).\r\nExplorer supports persistent files on mounted FAT32 disk volumes; the RAM filesystem is temporary.\r\n\r\nBIOS.IMG embeds the Easy OS BIOS image and verified ESSETUP1 installer ramdisk.\r\nGRUB4DOS 0.4.6a 2020-08-09 loads it into RAM and chainloads it.\r\nGRUB4DOS is GPL v2: see COPYING.TXT and SOURCE.ZIP.\r\nMatching source: https://github.com/chenall/grub4dos/tree/0da21fe58ac4df19ecb84608a6aa81b14326a9fb\r\n";
    let files: Vec<(&[u8], Vec<u8>)> = vec![
        (b"GRLDR;1", fs::read(assets.join("grldr"))?),
        (b"BIOS.IMG;1", fs::read(image)?),
        (b"MENU.LST;1", menu.to_vec()),
        (b"README.TXT;1", readme.to_vec()),
        (b"COPYING.TXT;1", fs::read(assets.join("COPYING"))?),
        (b"FONTLIC.TXT;1", fs::read(assets.join("../fonts/JetBrainsMono-OFL.txt"))?),
        (b"SOURCE.ZIP;1", fs::read(assets.join("source.zip"))?),
    ];
    let mut next = 23u32;
    let extents: Vec<u32> = files
        .iter()
        .map(|(_, bytes)| {
            let start = next;
            next += bytes.len().div_ceil(BLOCK) as u32;
            start
        })
        .collect();
    let sectors = next + 16;
    let mut iso = vec![0u8; sectors as usize * BLOCK];
    let pvd = &mut iso[16 * BLOCK..17 * BLOCK];
    descriptor(pvd, 1);
    field(pvd, 8, 32, b"EASY OS");
    field(pvd, 40, 32, b"EASY_OS");
    both32(pvd, 80, sectors);
    both16(pvd, 120, 1);
    both16(pvd, 124, 1);
    both16(pvd, 128, BLOCK as u16);
    both32(pvd, 132, 10);
    pvd[140..144].copy_from_slice(&19u32.to_le_bytes());
    pvd[148..152].copy_from_slice(&20u32.to_be_bytes());
    pvd[156..190].copy_from_slice(&record(&[0], 21, BLOCK as u32, true));
    for offset in [190, 318, 446, 574] {
        field(pvd, offset, 128, b"EASY OS");
    }
    for offset in [702, 739, 776] {
        field(pvd, offset, 37, b"");
    }
    for offset in [813, 830, 847, 864] {
        pvd[offset..offset + 16].fill(b'0');
    }
    pvd[881] = 1;
    let boot = &mut iso[17 * BLOCK..18 * BLOCK];
    descriptor(boot, 0);
    boot[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
    boot[71..75].copy_from_slice(&22u32.to_le_bytes());
    descriptor(&mut iso[18 * BLOCK..19 * BLOCK], 255);
    for (sector, little) in [(19, true), (20, false)] {
        let path = &mut iso[sector * BLOCK..(sector + 1) * BLOCK];
        path[0] = 1;
        path[2..6].copy_from_slice(&if little {
            21u32.to_le_bytes()
        } else {
            21u32.to_be_bytes()
        });
        path[6..8].copy_from_slice(&if little {
            1u16.to_le_bytes()
        } else {
            1u16.to_be_bytes()
        });
    }
    let mut directory = Vec::new();
    directory.extend(record(&[0], 21, BLOCK as u32, true));
    directory.extend(record(&[1], 21, BLOCK as u32, true));
    directory.extend(record(b"BOOT.CAT;1", 22, BLOCK as u32, false));
    for ((name, bytes), &extent) in files.iter().zip(&extents) {
        let len =
            u32::try_from(bytes.len()).map_err(|_| io::Error::other("ISO file exceeds 4 GiB"))?;
        directory.extend(record(name, extent, len, false));
        let start = extent as usize * BLOCK;
        iso[start..start + bytes.len()].copy_from_slice(bytes);
    }
    if directory.len() > BLOCK {
        return Err(io::Error::other("ISO root directory is full"));
    }
    iso[21 * BLOCK..21 * BLOCK + directory.len()].copy_from_slice(&directory);
    let catalog = &mut iso[22 * BLOCK..23 * BLOCK];
    catalog[0] = 1;
    catalog[30] = 0x55;
    catalog[31] = 0xaa;
    let sum = catalog[..32].chunks_exact(2).fold(0u16, |s, b| {
        s.wrapping_add(u16::from_le_bytes([b[0], b[1]]))
    });
    catalog[28..30].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
    catalog[32] = 0x88; // BIOS bootable, no emulation
    catalog[38..40].copy_from_slice(&4u16.to_le_bytes());
    catalog[40..44].copy_from_slice(&extents[0].to_le_bytes());
    fs::write(output, iso)
}

fn version(path: &Path) -> Option<(u64, u64)> {
    if path.extension()?.to_str()? != "iso" {
        return None;
    }
    let (major, minor) = path
        .file_stem()?
        .to_str()?
        .strip_prefix("EasyOS v")?
        .split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

pub fn export_versioned(source: &Path, directory: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let latest = fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter_map(|entry| version(&entry.path()))
        .max()
        .unwrap_or((0, 0));
    let (mut major, mut minor) = latest;
    let data = fs::read(source)?;
    loop {
        // Đếm minor tới tối đa 99 rồi nhảy sang major mới bắt đầu từ 1 (0.99 → 1.1).
        if minor >= 99 {
            major = major
                .checked_add(1)
                .ok_or_else(|| io::Error::other("ISO version overflow"))?;
            minor = 1;
        } else {
            minor = minor
                .checked_add(1)
                .ok_or_else(|| io::Error::other("ISO version overflow"))?;
        }
        let path = directory.join(format!("EasyOS v{major}.{minor}.iso"));
        // Reserve a new filename atomically, including concurrent debug/release builds.
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(&data).and_then(|_| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(error);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_order_and_concurrent_exports_never_overwrite() {
        let directory = std::env::current_dir()
            .unwrap()
            .join("Logs")
            .join(format!("iso_versions_{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let source = directory.join("input.bin");
        fs::write(&source, b"new image").unwrap();
        fs::write(directory.join("EasyOS v0.9.iso"), b"old image").unwrap();
        fs::write(directory.join("EasyOS.iso"), b"legacy image").unwrap();
        assert_eq!(version(Path::new("EasyOS v0.10.iso")), Some((0, 10)));
        assert_eq!(version(Path::new("EasyOS v0.bad.iso")), None);
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let source = source.clone();
                let directory = directory.clone();
                std::thread::spawn(move || export_versioned(&source, &directory).unwrap())
            })
            .collect();
        let mut versions: Vec<_> = workers
            .into_iter()
            .map(|w| {
                let path = w.join().unwrap();
                assert_eq!(fs::read(&path).unwrap(), b"new image");
                version(&path).unwrap()
            })
            .collect();
        versions.sort_unstable();
        assert_eq!(
            versions,
            (10..18).map(|minor| (0, minor)).collect::<Vec<_>>()
        );
        assert_eq!(
            fs::read(directory.join("EasyOS v0.9.iso")).unwrap(),
            b"old image"
        );
        assert_eq!(
            fs::read(directory.join("EasyOS.iso")).unwrap(),
            b"legacy image"
        );
        for entry in fs::read_dir(&directory).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn version_rolls_over_at_99_to_next_major_minor_one() {
        let directory = std::env::current_dir()
            .unwrap()
            .join("Logs")
            .join(format!("iso_rollover_{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let source = directory.join("input.bin");
        fs::write(&source, b"new image").unwrap();
        fs::write(directory.join("EasyOS v0.99.iso"), b"old image").unwrap();
        let first = export_versioned(&source, &directory).unwrap();
        assert_eq!(first.file_name().unwrap(), "EasyOS v1.1.iso");
        let second = export_versioned(&source, &directory).unwrap();
        assert_eq!(second.file_name().unwrap(), "EasyOS v1.2.iso");
        for entry in fs::read_dir(&directory).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }
        fs::remove_dir(directory).unwrap();
    }
}
