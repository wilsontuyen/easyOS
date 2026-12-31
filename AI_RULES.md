# QUY TẮC KIẾN TRÚC & PHÁT TRIỂN HỆ ĐIỀU HÀNH (EASY OS)

## 1. Môi trường và cấu trúc Workspace

- **Tên hệ điều hành:** Easy OS
- **Tên repository:** `easyOS` (runner package: `my_rust_os_runner`, workspace member: `kernel`)
- **Host phát triển:** Windows 11 (PowerShell hoặc Git Bash; luôn bọc đường dẫn có khoảng trắng trong dấu ngoặc kép `"..."`).
- **Ngôn ngữ chính:** Rust.
- **Kiến trúc đích:** `x86_64-unknown-none`.
- **Môi trường Rust:** Rust Nightly, `#![no_std]`, `#![no_main]`.
- **Trình giả lập & kiểm thử:** QEMU (Legacy BIOS & UEFI/OVMF) và VirtualBox.
- **Bootloader:** `bootloader` (`0.11.7`), giữ nguyên cấu hình Dual-Boot (Legacy BIOS + UEFI) hiện có của dự án.

### Quy tắc cấu trúc dự án

- **Thư mục gốc:** chứa `Cargo.toml`, `build.rs` (đóng gói ảnh đĩa BIOS/UEFI, `dual_hdd.img`, `installer.ramdisk` và xuất ISO) cùng chương trình runner `src/`.
- **`build_support/`:** logic gộp phân vùng FAT và đóng gói ảnh ISO Dual-Boot (`iso.rs`).
- **`kernel/`:** chứa mã nguồn nhân Easy OS (quản lý bộ nhớ/tiến trình, giao diện đồ họa HiDPI/4K & font TTF động, trình cài đặt đĩa, lưu trữ NVMe/AHCI/ATA/USB, hệ thống tệp VFS/FAT32/NTFS/ext/Btrfs/HFS/LVM/mdadm, mạng LAN/USB-LAN/Wi-Fi/SMB, Remote Desktop, đa ngôn ngữ i18n, PE Loader...).
- **`ui_core/`:** các thành phần giao diện dùng chung.
- **`tools/`:** asset khởi động ISO (`tools/iso_boot`), firmware Wi-Fi (`tools/firmware/wifi`), font và script công cụ (`tools/generate_languages.py`).
- **`docs/`:** các Architecture Decision Records (`ADR-*.md`), lộ trình driver và tài liệu kiến trúc.
- **`tests/`:** unit tests Rust và các kịch bản smoke test tự động trên QEMU / VirtualBox.
- **`conversations/` & `export_conversations.py`:** lưu trữ lịch sử trò chuyện riêng của dự án Easy OS.
- Các module phải tuân theo cấu trúc thực tế của repository. Không tự ý đổi tên, di chuyển hoặc tạo lại các module khi chưa kiểm tra mã nguồn hiện tại.

## 2. Tầm nhìn và mục tiêu của Easy OS

Easy OS hướng tới việc xây dựng một hệ điều hành độc lập bằng Rust, có nhân hệ điều hành riêng, quản lý bộ nhớ, tiến trình, lưu trữ, mạng, cơ chế chuyển quyền thực thi Ring 3, trình cài đặt độc lập và giao diện đồ họa riêng hỗ trợ song ngữ Việt – Anh.

Một mục tiêu dài hạn là xây dựng **Easy OS Windows Compatibility Environment**, cho phép chạy các ứng dụng Windows `.exe` trong một môi trường tương thích được kiểm soát.

Kiến trúc tương thích Windows hướng tới các thành phần:

1. **PE Loader:** Phân tích và nạp chương trình định dạng PE.
2. **Process and Memory Manager:** Quản lý tiến trình, không gian địa chỉ và quyền truy cập bộ nhớ.
3. **Windows API Compatibility Layer:** Cung cấp hoặc chuyển đổi các API Windows cần thiết.
4. **GUI Bridge:** Kết nối yêu cầu giao diện của ứng dụng Windows với giao diện gốc của Easy OS khi tương thích.
5. **Application Monitor:** Theo dõi hoạt động của ứng dụng trong phạm vi hệ thống cho phép.
6. **Binary Trace / Dynamic Binary Translation:** Nghiên cứu ghi nhận hoạt động thực thi và dịch mã động nhằm cải thiện khả năng tương thích hoặc hiệu năng.

Các thành phần trên là định hướng kiến trúc. Chỉ được xem là đã triển khai khi có mã nguồn và kiểm thử xác nhận.

## 3. Architecture Governance — Quy tắc quyết định kiến trúc

### 3.1. Nguyên tắc nền tảng

- Xem Easy OS là một hệ điều hành độc lập có khả năng xây dựng môi trường thực thi và tương thích ứng dụng, không chỉ là một PE Loader.
- Không chọn chiến lược thực thi ứng dụng Windows trước khi hoàn thành việc khảo sát kiến trúc hiện tại và so sánh các phương án khả thi.
- Phân biệt rõ kiến trúc CPU, kiến trúc kernel, mô hình tiến trình, định dạng executable và API tương thích. Không coi chúng là một vấn đề duy nhất.
- Không mặc định phải chuyển toàn bộ kernel sang 32-bit chỉ để hỗ trợ ứng dụng Windows 32-bit.
- Không mặc định Compatibility Mode, PE32 Loader hoặc Dynamic Binary Translation là phương án cuối cùng trước khi có quyết định kiến trúc được ghi nhận.

### 3.2. Windows Execution Environment

Môi trường thực thi ứng dụng Windows là một hệ thống gồm nhiều thành phần phối hợp:

- **Execution Backend:** thực thi mã máy bằng phương án đã được phê duyệt.
- **Executable Loader:** xác thực và chuẩn bị executable cùng các phụ thuộc.
- **Process Runtime:** quản lý trạng thái tiến trình, thread, stack, bộ nhớ và ABI.
- **Windows API Compatibility:** cung cấp các API cần thiết cho ứng dụng mục tiêu.
- **Application Monitor:** quan sát hoạt động của ứng dụng qua những điểm theo dõi xác định.
- **Binary Trace:** ghi nhận các khối mã thực thi cùng địa chỉ, ngữ cảnh và phụ thuộc cần thiết.
- **GUI Bridge:** xử lý khả năng kết nối yêu cầu giao diện Windows với giao diện native của Easy OS.
- **System Service Bridge:** xác định cách ứng dụng yêu cầu filesystem, networking và các dịch vụ khác.

Đây là các trách nhiệm logic, không bắt buộc phải tương ứng với các tiến trình hoặc crate riêng biệt.

### 3.3. Quy tắc Monitor và Binary Trace

- Phân biệt việc ghi nhận mã máy, theo dõi lời gọi API và theo dõi sự kiện hệ thống.
- Không giả định rằng dữ liệu nhị phân được ghi lại có thể thực thi độc lập ngoài ngữ cảnh ban đầu.
- Khi cần tái sử dụng hoặc dịch mã, phải xem xét địa chỉ, relocation, ABI, trạng thái CPU, phụ thuộc và tác dụng phụ của mã.
- Phân biệt dữ liệu quan sát trực tiếp với kết quả phân tích hoặc suy luận.
- Xác định rõ mục tiêu của Binary Trace: phân tích, gỡ lỗi, profiling, cache dịch mã hay một cơ chế thực thi khác. Không tự chọn mục tiêu khi chưa có quyết định kiến trúc.
- Mọi hoạt động giám sát phải tuân theo cơ chế cách ly và quyền truy cập của hệ điều hành.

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

- **EXISTING:** Đã có mã nguồn trong repository hiện tại (tương ứng nhãn `IMPLEMENTED` trong một số tài liệu cũ; ưu tiên dùng `EXISTING`).
- **BUILD-VERIFIED:** Đã xác nhận biên dịch thành công.
- **RUNTIME-VERIFIED:** Đã xác nhận hành vi bằng kiểm thử thực thi thực tế.
- **PLANNED:** Mới là mục tiêu hoặc thiết kế đề xuất.

Quy tắc báo cáo kiểm chứng:

- Không nâng trạng thái chỉ dựa vào báo cáo của một task nếu chưa có bằng chứng tương ứng.
- Phân biệt rõ kiểm thử bằng tệp PE tổng hợp (synthetic PE test) với kiểm thử ứng dụng Windows thực tế.
- Ghi nhận đầy đủ kiến trúc tệp thực thi, phụ thuộc, yêu cầu API, môi trường kiểm thử, kết quả quan sát được và các lỗi phát sinh.

## 4. PE Loader — Nạp chương trình Windows

Easy OS phát triển khả năng phân tích và nạp định dạng PE của Windows theo từng giai đoạn.

### Giai đoạn cơ bản

- Kiểm tra DOS Header và chữ ký `MZ`.
- Tìm và xác minh PE Signature (`PE\0\0`).
- Phân tích COFF Header.
- Phân tích Optional Header phù hợp với kiến trúc.
- Đọc Section Headers, bao gồm `.text`, `.data`, `.rdata` và các section khác.
- Kiểm tra giới hạn kích thước và tính hợp lệ của dữ liệu trước khi đọc hoặc ánh xạ.
- Xác định Entry Point và các yêu cầu bộ nhớ của image.

### Phân biệt định dạng

- **PE32 (`I386`, machine type `0x014C`):** Dùng cho ứng dụng Windows 32-bit.
- **PE32+ (`AMD64`, machine type `0x8664`):** Dùng cho ứng dụng Windows 64-bit.

Không được xem hai định dạng này là giống nhau. Loader phải xác định đúng kiến trúc và từ chối định dạng chưa được hỗ trợ. Không mô tả PE Loader là "tương thích Windows hoàn chỉnh" chỉ vì phân tích hoặc chạy được một tệp PE tổng hợp.

### Các bước mở rộng

- Ánh xạ các section vào không gian địa chỉ phù hợp.
- Xử lý base relocation khi cần thiết.
- Phân tích Import Directory và Export Directory.
- Xử lý import từ DLL thông qua Windows API Compatibility Layer.
- Xem xét TLS, exception handling, calling convention và các yêu cầu runtime.
- Chuẩn bị môi trường thực thi và chuyển quyền xuống Ring 3 khi các điều kiện an toàn đã được đáp ứng.

**Lưu ý:** Nạp thành công PE không đồng nghĩa với chạy được ứng dụng Windows hoàn chỉnh. Ứng dụng còn có thể phụ thuộc vào DLL, hệ thống tệp, tiến trình, dịch vụ, GUI và các API của Windows.

## 5. Quản lý bộ nhớ, Bảo mật và Ring 3

- Tuân theo cơ chế phân trang và quản lý bộ nhớ hiện có của Easy OS.
- Xác thực toàn bộ executable headers và dải địa chỉ bộ nhớ trước khi ánh xạ hoặc thực thi; không ánh xạ trực tiếp địa chỉ từ file PE mà bỏ qua kiểm tra giới hạn, quyền truy cập hoặc xung đột địa chỉ.
- Phân tách chặt chẽ vùng nhớ của kernel và ứng dụng người dùng (user/supervisor page permissions) và cô lập không gian địa chỉ của ứng dụng.
- Thiết lập quyền đọc, ghi và thực thi (`R/W/X`, `NX`) phù hợp cho từng vùng nhớ.
- Chuẩn bị stack, trạng thái CPU và Entry Point theo đúng calling convention và kiến trúc được hỗ trợ.
- Đảm bảo lỗi phát sinh từ ứng dụng (application faults) có thể được thu giữ và xử lý mà không làm sập kernel một cách không cần thiết.
- Không chuyển xuống Ring 3 khi chưa xác minh đủ các điều kiện an toàn, và tuyệt đối không làm suy yếu cơ chế bảo mật hay cô lập bộ nhớ của kernel chỉ để chạy thử một tệp thực thi.

## 6. Tương thích ứng dụng Windows 32-bit (Win32 Compatibility)

### 6.1. Mục tiêu dài hạn

Easy OS hướng tới chạy được các ứng dụng Windows 32-bit thực tế (ví dụ như `mIRC`), thay vì chỉ dừng lại ở các chương trình PE kiểm thử tổng hợp.

### 6.2. Chính sách kiến trúc

- Giữ nhân `x86_64` hiện tại làm kiến trúc mặc định, trừ khi có một ADR chính thức phê duyệt phương án nhân 32-bit riêng.
- Khảo sát tính khả thi của việc thực thi mã `x86` 32-bit dưới nhân `x86_64` hiện tại trước khi chốt chiến lược triển khai.
- Không giả định rằng việc hỗ trợ `x86_64` tự động mang lại môi trường thực thi Win32 hoạt động được.
- Đánh giá khách quan giữa thực thi 32-bit gốc (compatibility mode), target nhân 32-bit riêng, và giả lập / dịch mã nhị phân động (emulation / DBT) khi phù hợp.
- Tài liệu hóa rõ CPU mode, phân trang, chuyển mức đặc quyền, ABI và ràng buộc của bootloader trước khi triển khai.

### 6.3. Lộ trình tương thích PE32 và Win32

- Phát triển khả năng nạp PE32 tăng dần: xác thực header, ánh xạ section, relocation, phân giải import, phụ thuộc DLL, thiết lập stack và gọi Entry Point.
- Xây dựng tầng tương thích Win32 dựa trên các API thực sự được ứng dụng mục tiêu yêu cầu.
- Xem GUI, thông điệp cửa sổ (window messages), hệ thống tệp, mạng, dịch vụ tiến trình và phụ thuộc runtime Windows là các yêu cầu tương thích riêng biệt.
- Không bao giờ tuyên bố `mIRC` hay bất kỳ ứng dụng Windows thực tế nào hoạt động trên Easy OS nếu chưa thực sự chạy kiểm thử trong Easy OS.

## 7. Build và xuất ISO Easy OS (Dual-Boot BIOS + UEFI)

- Mỗi lần chạy `cargo build` hoặc `cargo build --release` ở thư mục gốc (`build.rs`) phải sử dụng đúng kernel artifact của chính lần build đó (`CARGO_BIN_FILE_KERNEL_kernel`) để tạo:
  - Ảnh đĩa BIOS (`bios.img`) và ảnh đĩa UEFI (`hdd_uefi.img`).
  - Ảnh ổ cứng gộp Dual-Boot (`dual_hdd.img`) và `installer.ramdisk` (kèm header `ESSETUP1` + CRC32) phục vụ cài đặt lên ổ đĩa.
  - Ảnh **ISO Dual-Boot (Legacy BIOS + UEFI)** (`easyos.iso`) thông qua `build_support/iso.rs`.
- Tự động xuất ISO vào `D:\SOFT\ISO\Easy OS`, đặt tên tăng dần `EasyOS v0.1.iso`, `EasyOS v0.2.iso`... Chọn phiên bản lớn nhất đang có rồi tăng phần số sau dấu chấm (sau `v0.9` là `v0.10`). Tuyệt đối không ghi đè hoặc xóa ISO cũ.
- Build đã cache vẫn phải xuất phiên bản ISO mới. Không chọn image dựa vào `mtime`; luôn lấy kernel artifact trực tiếp từ Cargo.
- Nếu xuất file thất bại, báo lỗi build rõ ràng. Có thể đổi thư mục đích bằng biến môi trường `EASYOS_EXPORT_DIR`. Các bộ kiểm thử tự động đặt `EASYOS_EXPORT_ISO=0` để giữ ISO trong `OUT_DIR` và tránh xuất bản image chứa fixture kiểm thử.
- Giữ đầy đủ asset nạp CD, giấy phép và mã nguồn/tài nguyên offline trong `tools/iso_boot` (cùng `tools/firmware/wifi`, `tools/fonts`); quá trình build bình thường không phụ thuộc việc tải công cụ qua mạng.
- Trước khi tuyên bố ISO chạy được trên một hypervisor hoặc phần cứng thật, phải boot kiểm thử thực tế trên môi trường đó:
  - **QEMU:** kiểm thử Legacy BIOS (SeaBIOS) và/hoặc UEFI (OVMF) tùy kịch bản.
  - **VirtualBox:** dùng `Other/Unknown (64-bit)`, Legacy BIOS hoặc EFI, bật Long Mode và PAE/NX.

## 8. Quy tắc ngôn ngữ giao diện (i18n)

### 8.1. Nguyên tắc viết message / text

- Mọi chuỗi hiển thị ra giao diện (message, label, thông báo, nút bấm, hướng dẫn) phải viết **tiếng Việt có dấu** (VD: `XÓA`, `TẠO`, `HỆ THỐNG`, `CẦN`). Tuyệt đối không viết tiếng Việt không dấu (VD: `XOA`, `TAO`, `HE THONG`, `CAN`) trong mã nguồn.
- Ngoại lệ duy nhất: **cụm từ xác nhận gõ phím** của trình cài đặt (`XOA BO`, `XOA TAT CA`, `XOA NHANH`) vì đường nhập xác nhận của trình cài đặt chỉ xử lý ASCII (`to_ascii_uppercase`), không gõ được dấu. Những cụm này giữ viết Latin không dấu và được dịch sang tiếng Anh (`ERASE`, `ERASE ALL`, `QUICK ERASE`) trong gói ngôn ngữ Anh.

### 8.2. Cập nhật gói ngôn ngữ

- Mỗi khi thêm một message/text tiếng Việt mới, phải **cùng lúc**:
  1. Thêm vào `kernel/src/languages/vi.json` với `khóa = giá trị` (tiếng Việt có dấu là khóa ổn định).
  2. Thêm bản dịch tiếng Anh vào `kernel/src/languages/en.json` cùng khóa, giữ nguyên đúng các chỗ trống định dạng (`{}`, `{:08X}`...) và phím tắt (`[H]`, `[N]`, `[F]`...).
  3. Chạy `python tools/generate_languages.py` để sinh lại `kernel/src/language_data.rs`, sau đó chạy `python tools/generate_languages.py --check` để xác nhận.

### 8.3. Quy tắc chung cho log hệ thống (System Log) — áp dụng toàn diện

- Mọi thông báo ghi vào `log_info` / `log_warn` / `log_error` có thể hiển thị trên System Log **phải viết bằng tiếng Việt có dấu** (là khóa trong gói ngôn ngữ) và **phải được dịch bằng `crate::i18n::tr()` khi hiển thị** trên System Log viewer.
- Không được hardcode tiếng Việt hoặc tiếng Anh trực tiếp vào `log_info` / `log_warn` / `log_error` mà không đi qua gói ngôn ngữ, tránh làm System Log hiển thị lẫn lộn ngôn ngữ.
- **Nội dung log được dịch lúc HIỂN THỊ (render), không phải lúc ghi.** Do ring buffer lưu bytes nguyên bản, dòng log ghi trước khi đổi ngôn ngữ giữ nguyên ngôn ngữ lúc phát sinh; dòng log hiển thị theo ngôn ngữ hiện hành khi render hoặc các dòng mới sau khi đổi hiển thị ngôn ngữ mới theo thiết kế.
- Log chẩn đoán kỹ thuật chỉ xuất ra serial (`serial_println`, crash screen) và không hiển thị trên GUI có thể giữ nguyên tiếng Việt, không bắt buộc đưa vào gói ngôn ngữ.
- Các log động chứa tham số runtime (ví dụ địa chỉ IP, tên máy từ gói mạng) hiển thị nguyên bản phần dữ liệu động.

### 8.4. Kiểm tra tự động

- `python tools/generate_languages.py --check` phải pass trước khi commit.
- Unit test `EASYOS_EXPORT_ISO=0 cargo test --test i18n` phải pass.

### 8.5. Quy tắc bắt buộc trước mỗi lần build / xuất `.iso`

Trước mỗi lần chạy `cargo build` hoặc `cargo build --release` để tạo và xuất `easyos.iso` vào `D:\SOFT\ISO\Easy OS`, phải thực hiện đúng trình tự:

1. **Quét mã nguồn tìm mọi chuỗi tiếng Việt hiển thị:** kiểm tra các file `.rs` (đặc biệt trong `kernel/src/` và `src/`), tìm mọi chuỗi văn bản hiển thị ra giao diện hoặc System Log được gọi qua `i18n::tr(...)`, `tr_write!(...)` hoặc truyền trực tiếp lên màn hình.
2. **Bổ sung bản dịch tiếng Anh cho chuỗi còn thiếu:** thêm đầy đủ khóa vào `kernel/src/languages/vi.json` và bản dịch tương ứng vào `kernel/src/languages/en.json`. Giữ nguyên placeholder định dạng (`{}`, `{:08X}`, ...), phím tắt và token xác nhận (`XOA BO` ↔ `ERASE`, ...). Đường dẫn, tên tệp, mật khẩu, nội dung soạn thảo và ID giao thức **không được dịch**. Không để giá trị rỗng trong `en.json`.
3. **Sinh lại tài nguyên ngôn ngữ:** chạy `python tools/generate_languages.py` để cập nhật `kernel/src/language_data.rs`.
4. **Kiểm tra bắt buộc:** chạy `python tools/generate_languages.py --check`. **Phải pass 100%** (đủ khóa, khớp placeholder, `language_data.rs` đồng bộ). Nếu thất bại thì **không được build/xuất `.iso`** cho đến khi sửa xong.
5. **Thực hiện build và xuất `.iso`:** chỉ sau khi bước 4 pass mới chạy `cargo build` (hoặc `cargo build --release`) theo quy tắc xuất phiên bản tại **§7**.

*(Tùy chọn: nếu muốn ISO boot mặc định tiếng Anh, build với `--features english-default`. Cả hai gói ngôn ngữ vẫn được nhúng trong kernel và người dùng có thể chuyển đổi trực tiếp trong Hệ thống → Ngôn ngữ.)*

**Trạng thái hiện tại (2026-12-31):** `python tools/generate_languages.py --check` đã **PASS 100%** (toàn bộ khóa `i18n::tr` và `tr_write!` trong `kernel/src` đã đồng bộ giữa `vi.json`, `en.json` và `language_data.rs`).

## 9. Quản lý và lưu trữ lịch sử trò chuyện dự án (Chat Logs)

- Mọi lịch sử trò chuyện (chat log) khi làm việc trong dự án Easy OS chỉ được lưu vào thư mục `conversations/` tại gốc dự án (`d:\Data\AI Code\my_rust_os\conversations\`).
- Khi cần xuất hoặc đồng bộ log hội thoại, sử dụng `export_conversations.py` để trích xuất và tự động cập nhật bảng mục lục `conversations/README.md`.
- Tuyệt đối không lưu log của dự án khác vào thư mục này và không xuất log của Easy OS sang thư mục dự án khác.
