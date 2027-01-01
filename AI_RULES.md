# QUY TẮC KIẾN TRÚC & PHÁT TRIỂN HỆ ĐIỀU HÀNH (EASY OS)

## 1. Môi trường và cấu trúc Workspace

* **Tên hệ điều hành:** Easy OS

* **Tên repository:** `easyOS` (runner package: `my_rust_os_runner`, workspace member: `kernel`)

* **Host phát triển:** Windows 11 (PowerShell hoặc Git Bash; luôn bọc đường dẫn có khoảng trắng trong dấu ngoặc kép `"..."`).

* **Ngôn ngữ chính:** Rust.

* **Kiến trúc đích:** `x86_64-unknown-none`.

* **Môi trường Rust:** Rust Nightly, `#![no_std]`, `#![no_main]`.

* **Trình giả lập & kiểm thử:** QEMU (Legacy BIOS & UEFI/OVMF) và VirtualBox.

* **Bootloader:** `bootloader` (`0.11.7`), giữ nguyên cấu hình Dual-Boot (Legacy BIOS + UEFI) hiện có của dự án.

### Quy tắc cấu trúc dự án

* **Thư mục gốc:** chứa `Cargo.toml`, `build.rs` (đóng gói ảnh đĩa BIOS/UEFI, `dual_hdd.img`, `installer.ramdisk` và xuất ISO) cùng chương trình runner `src/`.

* **`build_support/`:** logic gộp phân vùng FAT và đóng gói ảnh ISO Dual-Boot (`iso.rs`).

* **`kernel/`:** chứa mã nguồn nhân Easy OS (quản lý bộ nhớ/tiến trình, giao diện đồ họa HiDPI/4K & font TTF động, trình cài đặt đĩa, lưu trữ NVMe/AHCI/ATA/USB, hệ thống tệp VFS/FAT32/NTFS/ext/Btrfs/HFS/LVM/mdadm, mạng LAN/USB-LAN/Wi-Fi/SMB, Remote Desktop, đa ngôn ngữ i18n, PE Loader...).

* **`ui_core/`:** các thành phần giao diện dùng chung.

* **`tools/`:** asset khởi động ISO (`tools/iso_boot`), firmware Wi-Fi (`tools/firmware/wifi`), font và script công cụ (`tools/generate_languages.py`).

* **`docs/`:** các Architecture Decision Records (`ADR-*.md`), lộ trình driver và tài liệu kiến trúc.

* **`tests/`:** unit tests Rust và các kịch bản smoke test tự động trên QEMU / VirtualBox.

* **`conversations/` & `export_conversations.py`:** lưu trữ lịch sử trò chuyện riêng của dự án Easy OS.

* Các module phải tuân theo cấu trúc thực tế của repository. Không tự ý đổi tên, di chuyển hoặc tạo lại các module khi chưa kiểm tra mã nguồn hiện tại.

## 2. Tầm nhìn và mục tiêu của Easy OS

Easy OS hướng tới việc xây dựng một hệ điều hành độc lập bằng Rust, có nhân hệ điều hành riêng, quản lý bộ nhớ, tiến trình, lưu trữ, mạng, cơ chế chuyển quyền thực thi Ring 3, trình cài đặt độc lập và giao diện đồ họa riêng hỗ trợ song ngữ Việt – Anh.

Một mục tiêu dài hạn là xây dựng **Hệ sinh thái ứng dụng gốc `.BIE` (Binary Interface Executable — Ring 3)** kết hợp công cụ mô phỏng và chuyển đổi đa nền tảng (`bie-studio` chạy trên Windows, Linux, macOS):

1. **Nhân Easy OS (giữ gọn sạch):** Chỉ nạp và thực thi định dạng ứng dụng gốc **`.BIE`** thông qua **`.BIE` Loader**, **Process and Memory Manager** (cô lập `PML4[0]`, `W^X`, thu giữ lỗi Ring 3) và **Easy OS Native ABI** thống nhất (`easy.sys`, `easy.mem`, `easy.vfs`, `easy.ui`, `easy.net`) theo nguyên tắc **Zero-Trust / Capability-Based Security**.

2. **Công cụ ngoài đa nền tảng (`bie-studio`):** Đảm nhận việc phân tích tĩnh, mô phỏng thực thi (kể cả học động đa phiên), bắt mã nhị phân (Binary Trace / API Trace), chuyển hướng lời gọi hệ thống từ ứng dụng Windows (`PE`), Linux (`ELF`), macOS (`Mach-O`) sang Easy OS Native ABI và đóng gói thành tệp `.BIE`.

3. **Định dạng driver `.BID` (Binary Interface Driver — Ring 0):** Là định hướng dài hạn ở trạng thái `PLANNED`; tuyệt đối không tự ý nạp mã `.sys` vào Ring 0 khi chưa có ADR riêng được phê duyệt.

Mọi thành phần chỉ được xem là đã triển khai khi có mã nguồn và kiểm thử xác nhận theo §3.5.

## 3. Architecture Governance — Quy tắc quyết định kiến trúc

### 3.1. Nguyên tắc nền tảng

* Xem Easy OS là một hệ điều hành độc lập có khả năng xây dựng môi trường thực thi và tương thích ứng dụng, không chỉ là một PE Loader.

* Không chọn chiến lược thực thi ứng dụng trước khi hoàn thành việc khảo sát kiến trúc hiện tại và so sánh các phương án khả thi.

* Phân biệt rõ kiến trúc CPU, kiến trúc kernel, mô hình tiến trình, định dạng executable và API tương thích. Không coi chúng là một vấn đề duy nhất.

* Không mặc định phải chuyển toàn bộ kernel sang 32-bit chỉ để hỗ trợ ứng dụng 32-bit.

* Không mặc định Compatibility Mode, PE32 Loader hoặc Dynamic Binary Translation là phương án cuối cùng trước khi có quyết định kiến trúc được ghi nhận.

### 3.2. Windows Execution Environment

Môi trường thực thi ứng dụng là một hệ thống gồm nhiều thành phần phối hợp:

* **Execution Backend:** thực thi mã máy bằng phương án đã được phê duyệt.

* **Executable Loader:** xác thực và chuẩn bị executable cùng các phụ thuộc.

* **Process Runtime:** quản lý trạng thái tiến trình, thread, stack, bộ nhớ và ABI.

* **Native / Compatibility API:** cung cấp các API cần thiết cho ứng dụng mục tiêu.

* **Application Monitor:** quan sát hoạt động của ứng dụng qua những điểm theo dõi xác định.

* **Binary Trace:** ghi nhận các khối mã thực thi cùng địa chỉ, ngữ cảnh và phụ thuộc cần thiết.

* **GUI Bridge:** xử lý khả năng kết nối yêu cầu giao diện của ứng dụng với giao diện native của Easy OS.

* **System Service Bridge:** xác định cách ứng dụng yêu cầu filesystem, networking và các dịch vụ khác.

Đây là các trách nhiệm logic, không bắt buộc phải tương ứng với các tiến trình hoặc crate riêng biệt.

### 3.3. Quy tắc Monitor và Binary Trace

* Phân biệt việc ghi nhận mã máy, theo dõi lời gọi API và theo dõi sự kiện hệ thống.

* Không giả định rằng dữ liệu nhị phân được ghi lại có thể thực thi độc lập ngoài ngữ cảnh ban đầu.

* Khi cần tái sử dụng hoặc dịch mã, phải xem xét địa chỉ, relocation, ABI, trạng thái CPU, phụ thuộc và tác dụng phụ của mã.

* Phân biệt dữ liệu quan sát trực tiếp với kết quả phân tích hoặc suy luận.

* Xác định rõ mục tiêu của Binary Trace: phân tích, gỡ lỗi, profiling, cache dịch mã hay một cơ chế thực thi khác. Không tự chọn mục tiêu khi chưa có quyết định kiến trúc.

* Mọi hoạt động giám sát phải tuân theo cơ chế cách ly và quyền truy cập của hệ điều hành.

### 3.4. Bắt buộc trước khi thay đổi kiến trúc

Trước khi triển khai một thay đổi ảnh hưởng đến CPU mode, paging, GDT/IDT, context switch, process model, syscall ABI hoặc execution backend, phải:

1. Kiểm tra mã nguồn hiện tại và xác định chính xác những gì đã được triển khai.

2. Ghi lại các giả định, giới hạn và thành phần phụ thuộc.

3. So sánh các phương án kiến trúc khả thi, bao gồm ưu điểm, chi phí và rủi ro.

4. Tạo Architecture Decision Record (`docs/ADR-*.md`) cho quyết định có ảnh hưởng dài hạn.

5. Xác định tiêu chí chấp nhận và kiểm thử để chứng minh kết quả.

6. Chỉ triển khai sau khi phương án được thống nhất; thực hiện từng bước nhỏ, dễ review và không tự ý sửa đổi các phân hệ không liên quan khi chưa được chấp thuận.

Nếu chưa đủ thông tin để lựa chọn, hãy báo cáo các điểm chưa rõ và đề xuất kiểm tra có phạm vi giới hạn. Không tự chuyển sang triển khai tính năng kế tiếp.

### 3.5. Phân loại trạng thái kiến trúc và báo cáo kiểm chứng

Mỗi thành phần hoặc tính năng phải được phân loại thống nhất theo 4 mức:

* **EXISTING:** Đã có mã nguồn trong repository hiện tại (tương ứng nhãn `IMPLEMENTED` trong một số tài liệu cũ; ưu tiên dùng `EXISTING`).

* **BUILD-VERIFIED:** Đã xác nhận biên dịch thành công.

* **RUNTIME-VERIFIED:** Đã xác nhận hành vi bằng kiểm thử thực thi thực tế.

* **PLANNED:** Mới là mục tiêu hoặc thiết kế đề xuất.

Quy tắc báo cáo kiểm chứng:

* Không nâng trạng thái chỉ dựa vào báo cáo của một task nếu chưa có bằng chứng tương ứng.

* Phân biệt rõ kiểm thử bằng tệp tổng hợp (synthetic test) với kiểm thử ứng dụng thực tế.

* Ghi nhận đầy đủ kiến trúc tệp thực thi, phụ thuộc, yêu cầu API, môi trường kiểm thử, kết quả quan sát được và các lỗi phát sinh.

## 4. PE Loader — Phân tích và nạp chương trình PE

Easy OS duy trì khả năng phân tích và nạp định dạng PE phục vụ kiểm thử nền tảng và tái sử dụng cho công cụ chuyển đổi sang `.BIE`.

### Giai đoạn cơ bản

* Kiểm tra DOS Header và chữ ký `MZ`.

* Tìm và xác minh PE Signature (`PE\0\0`).

* Phân tích COFF Header.

* Phân tích Optional Header phù hợp với kiến trúc.

* Đọc Section Headers, bao gồm `.text`, `.data`, `.rdata` và các section khác.

* Kiểm tra giới hạn kích thước và tính hợp lệ của dữ liệu trước khi đọc hoặc ánh xạ.

* Xác định Entry Point và các yêu cầu bộ nhớ của image.

### Phân biệt định dạng

* **PE32 (`I386`, machine type `0x014C`):** Dùng cho ứng dụng Windows 32-bit.

* **PE32+ (`AMD64`, machine type `0x8664`):** Dùng cho ứng dụng Windows 64-bit.

Không được xem hai định dạng này là giống nhau. Loader phải xác định đúng kiến trúc và từ chối định dạng chưa được hỗ trợ. Không mô tả PE Loader là "tương thích Windows hoàn chỉnh" chỉ vì phân tích hoặc chạy được một tệp PE tổng hợp.

### Các bước mở rộng

* Ánh xạ các section vào không gian địa chỉ phù hợp.

* Xử lý base relocation khi cần thiết.

* Phân tích Import Directory và Export Directory.

* Xem xét TLS, exception handling, calling convention và các yêu cầu runtime.

* Chuẩn bị môi trường thực thi và chuyển quyền xuống Ring 3 khi các điều kiện an toàn đã được đáp ứng.

## 5. Quản lý bộ nhớ, Bảo mật và Ring 3

* Tuân theo cơ chế phân trang và quản lý bộ nhớ hiện có của Easy OS.

* Xác thực toàn bộ executable headers và dải địa chỉ bộ nhớ trước khi ánh xạ hoặc thực thi; không ánh xạ trực tiếp địa chỉ từ tệp thực thi mà bỏ qua kiểm tra giới hạn, quyền truy cập hoặc xung đột địa chỉ.

* **Toàn vẹn nhị phân (Tamper-Proof):** Mọi gói `.BIE` (và `.BID` trong tương lai) phải được xác thực toàn vẹn bằng mã băm **SHA-256** (và sẵn sàng cho chữ ký số **Ed25519**) trước khi nạp.

* **Zero-Trust / Capability-Based Security:** Ứng dụng `.BIE` chạy trong không gian cách ly, chỉ được truy cập tệp, mạng và giao diện theo quyền hạn cấp phép rõ ràng qua **Easy OS Native ABI**, không tự do đọc/ghi hệ thống tệp gốc (nền tảng chống ransomware).

* Phân tách chặt chẽ vùng nhớ của kernel và ứng dụng người dùng (user/supervisor page permissions) và cô lập không gian địa chỉ của ứng dụng.

* Thiết lập quyền đọc, ghi và thực thi (`R/W/X`, `NX`) phù hợp cho từng vùng nhớ.

* Chuẩn bị stack, trạng thái CPU và Entry Point theo đúng calling convention và kiến trúc được hỗ trợ.

* Đảm bảo lỗi phát sinh từ ứng dụng (application faults) có thể được thu giữ và xử lý mà không làm sập kernel một cách không cần thiết.

* Không chuyển xuống Ring 3 khi chưa xác minh đủ các điều kiện an toàn, và tuyệt đối không làm suy yếu cơ chế bảo mật hay cô lập bộ nhớ của kernel chỉ để chạy thử một tệp thực thi.

## 6. Định dạng ứng dụng `.BIE` & Chính sách đóng băng tầng Win32 trong nhân

### 6.1. Chiến lược kiến trúc (ADR-010)

* Nhân Easy OS giữ kiến trúc `x86_64` làm mặc định và ưu tiên thực thi tệp ứng dụng gốc **`.BIE` (Binary Interface Executable)** qua **Easy OS Native ABI**, không biến nhân thành bản sao của Windows, Linux hay macOS.

* Quá trình **mô phỏng ứng dụng gốc → bắt mã nhị phân & hành vi API → chuyển đổi ABI → đóng gói `.BIE`** được tách ra thành ứng dụng công cụ độc lập chạy trên Windows, Linux và macOS (chi tiết đặc tả và lộ trình xem tại `docs/ADR-010-bie-format-and-studio.md`).

* Các thành phần lõi đã kiểm chứng từ ADR-009 (cô lập `PML4[0]`, `W^X`, thu giữ lỗi Ring 3, chế độ 32-bit IA-32e Compatibility Mode, bộ đệm staging 64 MiB không cần RAM liên tục) được tái sử dụng làm nền tảng thực thi cho `.BIE`.

* Định dạng **`.BID` (Binary Interface Driver — Ring 0)** hiện ở trạng thái `PLANNED`; không triển khai nạp `.sys` vào Ring 0 cho đến khi có ADR riêng (ADR-011) phê duyệt.

### 6.2. Chính sách đóng băng `kernel/src/win32/`

* **Đóng băng `kernel/src/win32/` ở trạng thái hiện tại (ADR-009 Giai đoạn 1–4A):** Không tự ý mở rộng thêm Win32 File I/O, GUI/GDI, COMCTL32 hay Winsock vào nhân Easy OS trừ khi có yêu cầu và ADR mới phê duyệt.

* Giữ nguyên bộ kiểm thử tự động hiện có (`tests/process_isolation_smoke.py`) để chống hồi quy cho hạ tầng Ring 3 và quản lý bộ nhớ.

* Không bao giờ tuyên bố ứng dụng Windows, Linux hay macOS thực tế hoạt động trên Easy OS nếu tệp `.BIE` tương ứng chưa được chạy kiểm chứng thực tế trên Easy OS.

## 7. Build và xuất ISO Easy OS (Dual-Boot BIOS + UEFI)

* Mỗi lần chạy `cargo build` hoặc `cargo build --release` ở thư mục gốc (`build.rs`) phải sử dụng đúng kernel artifact của chính lần build đó (`CARGO_BIN_FILE_KERNEL_kernel`) để tạo:

  * Ảnh đĩa BIOS (`bios.img`) và ảnh đĩa UEFI (`hdd_uefi.img`).

  * Ảnh ổ cứng gộp Dual-Boot (`dual_hdd.img`) và `installer.ramdisk` (kèm header `ESSETUP1` + CRC32) phục vụ cài đặt lên ổ đĩa.

  * Ảnh **ISO Dual-Boot (Legacy BIOS + UEFI)** (`easyos.iso`) thông qua `build_support/iso.rs`.

* Tự động xuất ISO vào `D:\SOFT\ISO\Easy OS`, đặt tên tăng dần `EasyOS v0.1.iso`, `EasyOS v0.2.iso`... Chọn phiên bản lớn nhất đang có rồi tăng phần số sau dấu chấm (sau `v0.9` là `v0.10`). Tuyệt đối không ghi đè hoặc xóa ISO cũ.

* Build đã cache vẫn phải xuất phiên bản ISO mới. Không chọn image dựa vào `mtime`; luôn lấy kernel artifact trực tiếp từ Cargo.

* Nếu xuất file thất bại, báo lỗi build rõ ràng. Có thể đổi thư mục đích bằng biến môi trường `EASYOS_EXPORT_DIR`. Các bộ kiểm thử tự động đặt `EASYOS_EXPORT_ISO=0` để giữ ISO trong `OUT_DIR` và tránh xuất bản image chứa fixture kiểm thử.

* Giữ đầy đủ asset nạp CD, giấy phép và mã nguồn/tài nguyên offline trong `tools/iso_boot` (cùng `tools/firmware/wifi`, `tools/fonts`); quá trình build bình thường không phụ thuộc việc tải công cụ qua mạng.

* Trước khi tuyên bố ISO chạy được trên một hypervisor hoặc phần cứng thật, phải boot kiểm thử thực tế trên môi trường đó:

  * **QEMU:** kiểm thử Legacy BIOS (SeaBIOS) và/hoặc UEFI (OVMF) tùy kịch bản.

  * **VirtualBox:** dùng `Other/Unknown (64-bit)`, Legacy BIOS hoặc EFI, bật Long Mode và PAE/NX.

## 8. Quy tắc ngôn ngữ giao diện (i18n)

### 8.1. Nguyên tắc viết message / text

* Mọi chuỗi hiển thị ra giao diện (message, label, thông báo, nút bấm, hướng dẫn) phải viết **tiếng Việt có dấu** (VD: `XÓA`, `TẠO`, `HỆ THỐNG`, `CẦN`). Tuyệt đối không viết tiếng Việt không dấu (VD: `XOA`, `TAO`, `HE THONG`, `CAN`) trong mã nguồn.

* Ngoại lệ duy nhất: **cụm từ xác nhận gõ phím** của trình cài đặt (`XOA BO`, `XOA TAT CA`, `XOA NHANH`) vì đường nhập xác nhận của trình cài đặt chỉ xử lý ASCII (`to_ascii_uppercase`), không gõ được dấu. Những cụm này giữ viết Latin không dấu và được dịch sang tiếng Anh (`ERASE`, `ERASE ALL`, `QUICK ERASE`) trong gói ngôn ngữ Anh.

### 8.2. Cập nhật gói ngôn ngữ

* Mỗi khi thêm một message/text tiếng Việt mới, phải **cùng lúc**:

  1. Thêm vào `kernel/src/languages/vi.json` với `khóa = giá trị` (tiếng Việt có dấu là khóa ổn định).

  2. Thêm bản dịch tiếng Anh vào `kernel/src/languages/en.json` cùng khóa, giữ nguyên đúng các chỗ trống định dạng (`{}`, `{:08X}`...) và phím tắt (`[H]`, `[N]`, `[F]`...).

  3. Chạy `python tools/generate_languages.py` để sinh lại `kernel/src/language_data.rs`, sau đó chạy `python tools/generate_languages.py --check` để xác nhận.

### 8.3. Quy tắc chung cho log hệ thống (System Log) & Chặn log Serial — áp dụng toàn diện

* **Cấm ghi log ra cổng Serial (COM1) trong bản build mặc định và `--release`:**

  * Tuyệt đối không dùng `serial_println!` / `serial_print!` cho log vận hành, log tính năng hoặc log trạng thái thông thường.

  * Ở bản build mặc định (`cargo build`) và release (`cargo build --release`), `serial_println!` / `serial_print!` phải bị tắt hoàn toàn (biên dịch thành no-op, không ghi ra COM1).

  * Ngoại lệ duy nhất: chỉ được phép bật xuất serial khi chạy kiểm thử tự động có gắn cờ feature riêng (như `serial-log`, `isolation-self-test`, `context-self-test`) hoặc log khẩn cấp lúc sập nhân (`emergency_println!` trên panic / Double Fault). Không được bật mặc định các feature này.

* Mọi thông báo ghi vào `log_info` / `log_warn` / `log_error` hiển thị trên System Log **phải viết bằng tiếng Việt có dấu** (là khóa trong gói ngôn ngữ) và **phải được dịch bằng `crate::i18n::tr()` khi hiển thị** trên System Log viewer.

* Không được hardcode tiếng Việt hoặc tiếng Anh trực tiếp vào `log_info` / `log_warn` / `log_error` mà không đi qua gói ngôn ngữ, tránh làm System Log hiển thị lẫn lộn ngôn ngữ.

* **Nội dung log được dịch lúc HIỂN THỊ (render), không phải lúc ghi.** Do ring buffer lưu bytes nguyên bản, dòng log ghi trước khi đổi ngôn ngữ giữ nguyên ngôn ngữ lúc phát sinh; dòng log hiển thị theo ngôn ngữ hiện hành khi render hoặc các dòng mới sau khi đổi hiển thị ngôn ngữ mới theo thiết kế.

* Các log động chứa tham số runtime (ví dụ địa chỉ IP, tên máy từ gói mạng) hiển thị nguyên bản phần dữ liệu động.

### 8.4. Kiểm tra tự động

* `python tools/generate_languages.py --check` phải pass trước khi commit.

* Unit test `EASYOS_EXPORT_ISO=0 cargo test --test i18n` phải pass.

### 8.5. Quy tắc bắt buộc trước mỗi lần build / xuất `.iso`

Trước mỗi lần chạy `cargo build` hoặc `cargo build --release` để tạo và xuất `easyos.iso` vào `D:\SOFT\ISO\Easy OS`, phải thực hiện đúng trình tự:

1. **Quét mã nguồn tìm mọi chuỗi tiếng Việt hiển thị:** kiểm tra các file `.rs` (đặc biệt trong `kernel/src/` và `src/`), tìm mọi chuỗi văn bản hiển thị ra giao diện hoặc System Log được gọi qua `i18n::tr(...)`, `tr_write!(...)` hoặc truyền trực tiếp lên màn hình.

2. **Bổ sung bản dịch tiếng Anh cho chuỗi còn thiếu:** thêm đầy đủ khóa vào `kernel/src/languages/vi.json` và bản dịch tương ứng vào `kernel/src/languages/en.json`. Giữ nguyên placeholder định dạng (`{}`, `{:08X}`, ...), phím tắt và token xác nhận (`XOA BO` ↔ `ERASE`, ...). Đường dẫn, tên tệp, mật khẩu, nội dung soạn thảo và ID giao thức **không được dịch**. Không để giá trị rỗng trong `en.json`.

3. **Sinh lại tài nguyên ngôn ngữ:** chạy `python tools/generate_languages.py` để cập nhật `kernel/src/language_data.rs`.

4. **Kiểm tra bắt buộc (i18n & Serial):**

   * Chạy `python tools/generate_languages.py --check`. **Phải pass 100%** (đủ khóa, khớp placeholder, `language_data.rs` đồng bộ). Nếu thất bại thì **không được build/xuất `.iso`** cho đến khi sửa xong.

   * Đảm bảo bản build phát hành **không bật** các feature kiểm thử/serial (`serial-log`, `isolation-self-test`, `context-self-test`) theo quy tắc tại **§8.3**.

5. **Thực hiện build và xuất `.iso`:** chỉ sau khi bước 4 pass mới chạy `cargo build` (hoặc `cargo build --release`) theo quy tắc xuất phiên bản tại **§7**.

*(Tùy chọn: nếu muốn ISO boot mặc định tiếng Anh, build với `--features english-default`. Cả hai gói ngôn ngữ vẫn được nhúng trong kernel và người dùng có thể chuyển đổi trực tiếp trong Hệ thống → Ngôn ngữ.)*

**Trạng thái hiện tại (2027-01-01):** `python tools/generate_languages.py --check` đã **PASS 100%** (toàn bộ khóa `i18n::tr` và `tr_write!` trong `kernel/src` đã đồng bộ giữa `vi.json`, `en.json` và `language_data.rs`).

## 9. Quản lý và lưu trữ lịch sử trò chuyện dự án (Chat Logs)

* Mọi lịch sử trò chuyện (chat log) khi làm việc trong dự án Easy OS chỉ được lưu vào thư mục `conversations/` tại gốc dự án (`d:\Data\AI Code\my_rust_os\conversations\`).

* Khi cần xuất hoặc đồng bộ log hội thoại, sử dụng `export_conversations.py` để trích xuất và tự động cập nhật bảng mục lục `conversations/README.md`.

* Tuyệt đối không lưu log của dự án khác vào thư mục này và không xuất log của Easy OS sang thư mục dự án khác.