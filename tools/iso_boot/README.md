# BIOS CD bootstrap assets

`grldr` and `COPYING` are from the official GRUB4DOS 0.4.6a BIOS release
dated 2020-08-09. The matching source archive is included as `source.zip`.
The ISO includes both the license and source, alongside the unmodified
Easy OS BIOS image. No network download is needed during a build.

- Release: https://github.com/chenall/grub4dos/releases/tag/2020-08-09-0da21fe
- Source commit: `0da21fe58ac4df19ecb84608a6aa81b14326a9fb`
- Source ZIP: https://codeload.github.com/chenall/grub4dos/zip/0da21fe58ac4df19ecb84608a6aa81b14326a9fb
- Source ZIP SHA256: `b2ceb25968dab8e40bd88ebd76c203b38b37d5050482dc36b4bb7f83d94f0a08`
- Original release 7z SHA256: `73fd88d7eb231bf0321f6159e0f40e7d4dd18529d8b6f6dde2a0f1b2555c571f`

The CD bootstrap only maps BIOS.IMG into RAM and chainloads its MBR. The
kernel's Rust bootloader, CPU mode, paging and syscall ABI are unchanged.
