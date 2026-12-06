# ADR-002: Trình cài đặt BIOS, Quản lý phân vùng kiểu Windows Setup và FAT32

Ngày: 2026-12-06. Phạm vi người dùng yêu cầu: cài Easy OS từ ISO vào ổ đĩa,
có trình quản lý phân vùng kiểu Windows Setup (xem danh sách phân vùng hiện có
và vùng trống Unallocated, Tạo mới tùy chỉnh dung lượng MiB, Xóa, Định dạng
FAT32), sau đó cài đặt và boot trực tiếp từ ổ đĩa mà không cần ISO.

## Audit và quyết định

- Hiện chỉ có RAM filesystem; chưa tích hợp driver block device, ATA vào kernel/GUI.
- VM Test Easy OS có VDI 20 GiB trên IDE PIIX4. Tuyệt đối không dùng VDI của người dùng làm ổ kiểm thử tự động.
- Bootloader Rust 0.11.17 đang dùng chỉ đọc root FAT12/FAT16 (`bios-stage-2` chưa cài `read_root_dir` cho FAT32) và chiếm 2 mục MBR đầu (`#1` type `0x20` stage-2, `#2` boot FAT16).
- ISO đang chainload image BIOS qua GRUB4DOS; giữ nguyên cách boot và mã bootloader, CPU mode, paging, scheduler và syscall ABI.

| Phương án | Hệ quả | Quyết định |
|---|---|---|
| Sửa/thay bootloader để nạp trực tiếp từ FAT32 | Đụng bootloader đang được yêu cầu giữ nguyên, tăng phạm vi sửa | Hoãn |
| Giữ vùng boot BIOS đầu đĩa (`#1`, `#2`) + Quản lý phân vùng MBR/EBR cho phần còn lại | Bootloader không đổi; hỗ trợ tạo/xóa/format nhiều phân vùng FAT32 và giữ nguyên phân vùng dữ liệu ngoài vùng boot | Chọn |
| Chỉ cho xóa trắng toàn bộ ổ thành 1 phân vùng cố định | Thiếu tùy chọn chia ổ đĩa theo yêu cầu người dùng | Không chọn |

### Thiết kế chi tiết

1. **Driver lưu trữ (`block.rs`, `ata.rs`):**
   - ATA PIO polling có giới hạn vòng lặp (timeout) cho IDE legacy (`0x1F0`, `0x170`), sector 512 byte, LBA28, hỗ trợ ổ 64 MiB đến 128 GiB.
   - Loại bỏ ổ ATAPI/CD-ROM khỏi danh sách ổ đích. SATA/AHCI/NVMe chưa hỗ trợ.

2. **Đóng gói Payload cài đặt (`build.rs`):**
   - Tạo `bios.img` gốc (không kèm ramdisk) cho boot trực tiếp và làm payload cài đặt.
   - Đóng gói `bios.img` kèm header `ESSETUP1` (độ dài + CRC32) làm ramdisk của ảnh BIOS nằm trong ISO (`iso_bios.img` -> `easyos.iso`).
   - Khi boot từ ISO, kernel nhận ramdisk qua `BootInfo`; khi boot từ ổ cứng đã cài, không tốn RAM cho payload cài đặt.

3. **Quản lý phân vùng kiểu Windows Setup (`install_disk.rs`, `installer_gui.rs`):**
   - Đọc bảng phân vùng MBR (và chuỗi EBR nếu có phân vùng mở rộng `0x05`/`0x0F`) cùng nhãn BPB FAT32 trên ổ được chọn.
   - Dành vùng đầu đĩa căn lề 1 MiB (`0 .. boot_reserved_lba`) cho Easy OS BIOS Bootloader. Nếu trên ổ có phân vùng cũ đè lên vùng này, hiển thị cảnh báo yêu cầu xóa phân vùng chồng lấn trước khi cài; các phân vùng nằm từ `boot_reserved_lba` trở đi được giữ nguyên dữ liệu nếu người dùng không chọn Xóa/Format.
   - Hỗ trợ tối đa 4 phân vùng người dùng trên mỗi ổ:
     - 1–2 phân vùng người dùng: lưu trực tiếp ở MBR Primary `#3` và `#4` (type `0x0C` FAT32 LBA).
     - 3–4 phân vùng người dùng: MBR `#3` là Primary 1, MBR `#4` là Extended (`0x0F`) chứa chuỗi EBR căn lề 1 MiB cho các phân vùng logic kế tiếp.
   - Thao tác trên GUI (giống Windows Setup):
     - Chọn ổ đĩa đích (`Disk 0..3`), xem Model, Serial, tổng dung lượng và nút `Refresh`.
     - Xem bảng phân vùng và các khoảng `Unallocated Space` (Vùng trống chưa phân bổ).
     - **New (`[N]`):** Nhập dung lượng phân vùng mới theo MiB (tối thiểu 36 MiB để đủ chuẩn >= 65.525 cluster FAT32, mặc định điền tối đa vùng trống đang chọn).
     - **Delete (`[D]`):** Xóa phân vùng đang chọn thành `Unallocated Space` (tự gộp các khoảng trống liền kề).
     - **Format (`[F]`):** Đánh dấu định dạng nhanh FAT32 cho phân vùng đang chọn.
     - **Reset (`[R]`):** Hủy các thay đổi nháp, đọc lại bảng phân vùng thực tế từ ổ đĩa.
     - **Install (`[Enter]`):** Chọn phân vùng FAT32 đích (hoặc chọn trực tiếp `Unallocated Space` để tự tạo phân vùng FAT32 chiếm hết khoảng trống đó) -> mở hộp xác nhận yêu cầu gõ đúng `ERASE` mới bắt đầu ghi xuống ổ đĩa.
   - Mọi thao tác `New` / `Delete` / `Format` chỉ cập nhật bản kế hoạch trên RAM cho đến khi người dùng xác nhận `ERASE`.

4. **Ghi, kiểm tra và phạm vi lưu trữ:**
   - Tiến trình ghi chạy theo từng bước nhỏ trong vòng lặp GUI (hiển thị thanh tiến độ % trực tiếp): vô hiệu hóa tạm sector 0 -> ghi vùng boot -> định dạng nhanh FAT32 cho các phân vùng cần format (`EASY OS` cho phân vùng cài đặt, `EASY DATA` cho phân vùng phụ) -> ghi EBR (nếu có) -> xóa GPT phụ ở cuối đĩa nếu không vướng phân vùng giữ lại -> đọc kiểm tra lại vùng boot, BPB/FSInfo/FAT/EBR -> commit MBR cuối cùng và đọc kiểm tra lại sector 0.
   - FAT32 được tạo bền trên ổ đĩa thật/ảo. Desktop Explorer hiện vẫn dùng RAM filesystem; việc mount và lưu file người dùng trực tiếp lên phân vùng FAT32 là hạng mục riêng, không báo cáo là đã có trong đợt này.

## Tiêu chí chấp nhận

1. Mở Setup, chuyển ổ, thử Tạo mới / Xóa / Format nháp rồi bấm Hủy/Đóng hoàn toàn không ghi byte nào xuống ổ đĩa.
2. Chia nhiều phân vùng FAT32 (ví dụ Hệ thống + Dữ liệu + vùng trống Unallocated), xác nhận `ERASE` chỉ ghi đúng ổ được chọn; lỗi I/O không báo thành công.
3. Cài lại/format phân vùng hệ thống không làm mất phân vùng dữ liệu đã có ở phía sau.
4. BPB, số cluster (>= 65.525), 2 bảng FAT, FSInfo, bản boot dự phòng, MBR/EBR hợp lệ chuẩn FAT32.
5. Cài từ ISO lên ổ kiểm thử QEMU, tháo ISO, boot chỉ từ ổ cứng vào thẳng Desktop và mở lại Setup thấy đúng các phân vùng đã chia.
6. Lặp lại kiểm thử cài đặt từ ISO và boot từ VDI kiểm thử riêng trên VirtualBox.
7. Toàn bộ bộ regression GUI và quy tắc xuất phiên bản ISO vẫn đạt.

Trạng thái hiện tại: **RUNTIME-VERIFIED** (2026-12-06)
- `tests/disk_installer_smoke.py`: Xác nhận thao tác nháp/hủy giữ nguyên 0 byte thay đổi, chia 3 phân vùng FAT32 (MBR + Extended/EBR) + vùng trống Unallocated, không đụng ổ thứ 2, kiểm tra BPB/FSInfo/2 FAT/README, boot thẳng từ ổ cứng không cần ISO, và cài lại + Format phân vùng 1 vẫn bảo toàn nguyên vẹn dữ liệu phân vùng 2.
- `tests/virtualbox_installer_smoke.py`: Xác nhận cài đặt chia 2 phân vùng FAT32 (`100 MiB` + `120 MiB`) từ ISO lên VDI kiểm thử độc lập trên VirtualBox (Other_64, PIIX4 IDE, Legacy BIOS), tháo ISO và boot trực tiếp từ VDI vào Desktop.
- Regression: `system_menu_smoke.py`, `windows_smoke.py`, `build_export_smoke.py` đều PASS.
- Chưa bao gồm (PLANNED riêng): Mount và đọc/ghi file người dùng bền vững từ Desktop Explorer trực tiếp lên phân vùng FAT32.
