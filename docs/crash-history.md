# Disk Properties fix and crash history

The labeled-partition Properties panic was a `copy_from_slice` length mismatch:
`b" ["` is two bytes but the destination was three. The same rendering path now
reserves the actual title suffix length, copies only the truncated model bytes,
uses window-relative list height, and spaces/hit-tests partition rows consistently.
Read failures are logged and leave Explorer usable. The existing Properties
reader still uses Setup's four-partition/64 MiB minimum planner; it reports that
limit rather than crashing on larger partition counts. The main Explorer drive
list continues to support more partitions independently.

## Persistent fatal record

The ordinary System Log is a 256-entry RAM ring. Panic, double fault, general
protection fault, and page fault handlers now also attempt to save a timestamped
fatal diagnostic. At the next GUI boot, the newest valid record is imported as
Error entries into System Log. Earlier builds did not persist these diagnostics,
so their past crashes cannot be reconstructed.

`crash_record::Journal` uses two alternating 512-byte sectors, offsets 3 and 4
within a FAT32 partition formatted by Easy OS. These are reserved sectors;
boot (0), FSInfo (1), drive code (2), backup boot/FSInfo (6/7), FATs, directories,
and file contents are untouched. Each record has a version, sequence, UTF-8
message (up to 484 bytes), and CRC32. A damaged newer record falls back to the
older valid one. This is a latest-fatal diagnostic, not a complete persistent log.

Before enabling writes, the boot sector must match Easy OS's exact formatter
template, and both destinations must be empty or carry our journal magic. Foreign
FAT32 volumes and occupied reserved sectors are left alone. Before each fatal
write, the partition identity, boot checksum and destination ownership are checked
again to reject a stale target after repartitioning. ATA cache is flushed.

The target and I/O buffer are static. Fatal handlers disable interrupts and use
`try_lock`, bounded ATA polling, and emergency serial output, bypassing VFS and
the regular Logger mutex. They do not allocate memory or change CPU stacks,
paging, calling conventions, or boot configuration.

Persistence becomes available when the GUI starts with an eligible IDE FAT32
volume, or after Explorer creates one. With no eligible volume, only RAM/serial
diagnostics are available and System Log reports that condition. Early boot
failures, sudden power loss, triple faults, hard hangs, disk failure, or a fault
inside the journal critical section cannot be guaranteed to leave a record.

## Verification

- `tests/crash_record.rs`: CRC/UTF-8 bounds, alternating records, damaged write
  fallback, refused foreign/occupied volumes, changed partition/volume, I/O error.
- `tests/disk_properties_crash_smoke.py`: real QEMU mouse/keyboard Properties
  with an 11-byte label and 40-byte model, moved window, deliberate panic in a
  fixture-only build, power cycle and visible System Log recovery in a normal
  build. Byte comparisons confirm only the reserved record sector changes.
- `crash-self-test` is opt-in and excluded from the delivered normal ISO.
