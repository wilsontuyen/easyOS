# ADR-003: Persistent FAT32 access from Explorer

The user selected persistent FAT32 storage after reviewing the distinction from the existing RAM filesystem. The current kernel already supplies bounded ATA sector I/O and an MBR/EBR installer/formatter; Explorer previously listed devices/partitions but could edit only RAM nodes.

Decision: add a bounded, allocation-free FAT32 driver over `BlockDevice`. Reuse the existing shared node cache and Easy Note editor, tagging cached nodes with their mounted volume and directory entry. Load directories on entry. Keep the RAM root and its existing applications. Double-click or Enter on `<A1>` mounts the first valid FAT32 data partition; Properties continues to show the partition manager. No automatic formatting or writes to unformatted disks.

Alternatives considered: mapping physical disks to RAM would not persist data; using the cached fatfs 0.3.6 crate requires its unavailable core_io dependency for no_std and would add a new I/O abstraction. A small driver fits the current fixed buffers and existing BlockDevice tests without heap or CPU/ABI changes.

Writes validate partition boundaries, FAT geometry and mirrored FAT entries. File saves allocate replacement data before committing the directory entry, flush the device, then free the old chain. Read/write/flush failures disable further writes on that mounted cache until reboot. This is not a journaled filesystem: interrupted mutations can leave orphan clusters or duplicate names during rename; no automatic repair is attempted.

Initial limits match the existing UI: 64 cached nodes (including RAM nodes and volume roots), 4 mounted volumes, 512-byte editable files and 24-byte ASCII names for creation. Existing UTF-16 long names are decoded when they fit; oversized names use the short alias. Larger files are listed but cannot be opened in Easy Note. Nonempty directories must be emptied before deletion. FAT12/16, exFAT, NTFS, GPT and FAT32 with disabled FAT mirroring are not mounted.

Acceptance checks:

- Host driver tests: long names, nested directories, directory chain extension, alias collisions, overwrite, remount, rename/delete, duplicate/invalid names, invalid BPB, mirrored FAT consistency, partition isolation and injected write failure.
- QEMU GUI regression: single-click selection, double-click `<A1>`, create folder/file, save through Easy Note, rename, independent raw-disk inspection, fresh QEMU boot with the same disk in a sparse IDE slot, reopen the saved text, delete and return to drives.

Commands: `rtk proxy rustc --edition 2021 --test tests/fat32_driver.rs -o target/fat32_driver_tests.exe`, `rtk proxy target/fat32_driver_tests.exe`, `rtk proxy python tests/fat32_explorer_smoke.py`. GUI tests create dedicated disk fixtures under `Logs/fat32_explorer_smoke` and disable ISO export.

Validation on 2026-12-06: BUILD-VERIFIED and RUNTIME-VERIFIED on QEMU. All four host driver tests passed, including MBR/EBR discovery, read-only entries and divergent FAT rejection. The GUI regression passed creation, save, rename, independent disk parsing, persistence across separate QEMU processes, sparse IDE detection, duplicate rejection, deletion and navigation. Other hypervisors have not been tested for this change.

Address bar update (2026-12-06): Explorer displays breadcrumb chips such as `A1 > Projects > RustOS`, while edit mode and Copy Path obtain the canonical `<A1>/Projects/RustOS` string directly from filesystem ancestry. Clicking the bar or Ctrl+L selects the editable path; Enter resolves a directory, Escape restores the current location. Invalid paths and file targets leave the browser location unchanged. Relative paths, `.`/`..`, custom drive codes and case-insensitive lookup are supported; copied paths retain stored name casing and numeric zero padding. Breadcrumb elision never shortens copied data. Path buffers cover the full current node/name bounds and report overflow instead of truncating. Copy Path uses the shared text clipboard inside Easy OS, with Ctrl+V supported in address fields and Easy Note; host clipboard integration is not implemented.

Validation: all three `tests/fs_paths.rs` tests passed. `tests/explorer_address_smoke.py` passed breadcrumb/edit screenshots, caret placement, canonical Copy Path pasted into a real saved FAT32 file, absolute/relative navigation, error preservation, K000, and full copying/editing of paths longer than 256 bytes. Screenshots and dedicated disk fixtures are under `Logs/explorer_address_smoke`.
