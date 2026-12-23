# QUY TẮC KIẾN TRÚC HỆ ĐIỀU HÀNH (EASY OS - PE LOADER EDITION)

## 1. Môi trường và cấu trúc Workspace

- **Tên hệ điều hành:** Easy OS
- **Tên repository:** `easyOS`
- **Host phát triển:** Windows 11, sử dụng PowerShell.
- **Ngôn ngữ chính:** Rust.
- **Kiến trúc đích:** `x86_64-unknown-none`.
- **Môi trường Rust:** Rust Nightly, `#![no_std]`, `#![no_main]`.
- **Trình giả lập:** QEMU.
- **Bootloader:** Giữ nguyên bootloader và cấu hình hiện có của dự án.

### Quy tắc cấu trúc dự án

- Thư mục gốc chứa các tệp cấu hình build và chương trình khởi chạy QEMU.
- Thư mục `kernel/` chứa mã nguồn nhân Easy OS.
- Các module phải tuân theo cấu trúc thực tế của repository.
- Không tự ý đổi tên, di chuyển hoặc tạo lại các module khi chưa kiểm tra mã nguồn hiện tại.

## 2. Tầm nhìn và mục tiêu của Easy OS

Easy OS hướng tới việc xây dựng một hệ điều hành độc lập bằng Rust, có nhân hệ điều hành riêng, quản lý bộ nhớ, tiến trình, cơ chế chuyển quyền thực thi Ring 3 và giao diện đồ họa riêng.

Một mục tiêu dài hạn là xây dựng **Easy OS Windows Compatibility Environment**, cho phép chạy các ứng dụng Windows `.exe` trong một môi trường tương thích được kiểm soát.

Kiến trúc này hướng tới các thành phần:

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

- Execution Backend: thực thi mã máy bằng phương án đã được phê duyệt.
- Executable Loader: xác thực và chuẩn bị executable cùng các phụ thuộc.
- Process Runtime: quản lý trạng thái tiến trình, thread, stack, bộ nhớ và ABI.
- Windows API Compatibility: cung cấp các API cần thiết cho ứng dụng mục tiêu.
- Application Monitor: quan sát hoạt động của ứng dụng qua những điểm theo dõi xác định.
- Binary Trace: ghi nhận các khối mã thực thi cùng địa chỉ, ngữ cảnh và phụ thuộc cần thiết.
- GUI Bridge: xử lý khả năng kết nối yêu cầu giao diện Windows với giao diện native của Easy OS.
- System Service Bridge: xác định cách ứng dụng yêu cầu filesystem, networking và các dịch vụ khác.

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
4. Tạo Architecture Decision Record (ADR) cho quyết định có ảnh hưởng dài hạn.
5. Xác định tiêu chí chấp nhận và kiểm thử để chứng minh kết quả.
6. Chỉ triển khai sau khi phương án được thống nhất.

Nếu chưa đủ thông tin để lựa chọn, hãy báo cáo các điểm chưa rõ và đề xuất kiểm tra có phạm vi giới hạn. Không tự chuyển sang triển khai tính năng kế tiếp.

### 3.5. Phân loại trạng thái kiến trúc

Mỗi thành phần phải được phân loại là:

- **EXISTING:** Có trong mã nguồn hiện tại.
- **BUILD-VERIFIED:** Đã xác nhận build thành công.
- **RUNTIME-VERIFIED:** Đã xác nhận hành vi bằng kiểm thử thực tế.
- **PLANNED:** Mới là mục tiêu hoặc thiết kế đề xuất.

Không nâng trạng thái chỉ dựa vào báo cáo của một task nếu chưa có bằng chứng tương ứng.

## 4. PE Loader — Nạp chương trình Windows

Easy OS cần có khả năng phân tích định dạng PE của Windows theo từng giai đoạn.

### Giai đoạn cơ bản

- Kiểm tra DOS Header và chữ ký `MZ`.
- Tìm và xác minh PE Signature.
- Phân tích COFF Header.
- Phân tích Optional Header phù hợp với kiến trúc.
- Đọc Section Headers, bao gồm `.text`, `.data`, `.rdata` và các section khác.
- Kiểm tra giới hạn kích thước và tính hợp lệ của dữ liệu trước khi đọc hoặc ánh xạ.
- Xác định Entry Point và các yêu cầu bộ nhớ của image.

### Phân biệt định dạng

- **PE32:** Thường dùng cho ứng dụng Windows 32-bit.
- **PE32+:** Thường dùng cho ứng dụng Windows 64-bit.

Không được xem hai định dạng này là giống nhau. Loader phải xác định đúng kiến trúc và từ chối định dạng không được hỗ trợ.

### Các bước mở rộng

- Ánh xạ các section vào không gian địa chỉ phù hợp.
- Xử lý base relocation khi cần thiết.
- Phân tích Import Directory và Export Directory.
- Xử lý import từ DLL thông qua Windows API Compatibility Layer.
- Xem xét TLS, exception handling, calling convention và các yêu cầu runtime.
- Chuẩn bị môi trường thực thi và chuyển quyền xuống Ring 3 khi các điều kiện an toàn đã được đáp ứng.

**Lưu ý:** Nạp thành công PE không đồng nghĩa với chạy được ứng dụng Windows hoàn chỉnh. Ứng dụng còn có thể phụ thuộc vào DLL, hệ thống tệp, tiến trình, dịch vụ, GUI và các API của Windows.

## 5. Quản lý bộ nhớ và Ring 3

- Tuân theo cơ chế phân trang và quản lý bộ nhớ hiện có của Easy OS.
- Không ánh xạ trực tiếp địa chỉ từ file PE mà bỏ qua kiểm tra giới hạn, quyền truy cập hoặc xung đột địa chỉ.
- Phân tách vùng nhớ của kernel và ứng dụng người dùng theo kiến trúc đã triển khai.
- Thiết lập quyền đọc, ghi và thực thi phù hợp cho từng vùng nhớ.
- Chuẩn bị stack, trạng thái CPU và Entry Point theo đúng calling convention và kiến trúc được hỗ trợ.
- Không chuyển xuống Ring 3 khi chưa xác minh các điều kiện cần thiết

## Windows 32-bit Application Compatibility

### Long-term Goal
Easy OS aims to run real 32-bit Windows applications, including applications such as mIRC, rather than only synthetic PE test programs.

### Architecture Policy
- Keep the existing x86-64 kernel as the default architecture unless an explicit architectural decision approves a separate 32-bit kernel.
- Investigate the feasibility of executing 32-bit x86 code under the current kernel before choosing an implementation strategy.
- Do not assume that x86-64 support automatically provides a working Win32 execution environment.
- Evaluate native 32-bit execution, a separate 32-bit kernel target, and emulation or dynamic binary translation when appropriate.
- Document CPU mode, paging, privilege transitions, ABI, and bootloader constraints before implementation.

### PE32 and Win32 Compatibility
- Distinguish PE32 (I386, machine type 0x14C) from PE32+ (AMD64, machine type 0x8664).
- Do not describe the PE loader as Windows-compatible merely because it can parse or execute a synthetic PE file.
- Develop PE32 loading capabilities incrementally, including validation, section mapping, relocations, import resolution, DLL dependencies, stack setup, and entry-point execution as required.
- Build a Win32 compatibility layer based on APIs actually required by target applications.
- Treat GUI, window messages, filesystem, networking, process services, and Windows runtime dependencies as separate compatibility requirements.
- Do not assume that a Windows executable can run without the Windows APIs and runtime components it expects.

### Security and Isolation
- Validate executable headers and memory ranges before mapping or executing them.
- Enforce user/supervisor page permissions and isolate application address spaces.
- Ensure application faults can be handled without unnecessarily crashing the kernel.
- Never weaken kernel security or memory isolation merely to make a test executable run.

### Verification and Reporting
- Label every feature as IMPLEMENTED, BUILD-VERIFIED, RUNTIME-VERIFIED, or PLANNED.
- Distinguish synthetic PE tests from real Windows application tests.
- Record the exact executable architecture, dependencies, API requirements, test environment, observed output, and failures.
- Never claim that mIRC or another real Windows application works unless it has actually been tested in Easy OS.
- Audit existing code before proposing architectural changes.
- Implement one small, reviewable task at a time, with explicit acceptance criteria.
- Do not modify unrelated subsystems without approval.

## Build và xuất ISO Easy OS

- Mỗi lần `cargo build` hoặc `cargo build --release` ở thư mục gốc phải tạo
  cả `bios.img` và ISO boot Legacy BIOS chứa đúng image vừa build.
- Tự động xuất ISO vào `D:\SOFT\ISO\Easy OS`, tên `EasyOS v0.1.iso`,
  `EasyOS v0.2.iso`... Chọn phiên bản lớn nhất đang có rồi tăng phần sau dấu
  chấm; sau `v0.9` là `v0.10`. Không ghi đè hoặc xóa ISO cũ.
- Build đã cache vẫn xuất phiên bản ISO mới. Không chọn image dựa vào mtime;
  lấy kernel artifact từ Cargo và dùng image của chính lần build đó.
- Nếu xuất file thất bại, báo lỗi build rõ ràng. Có thể đổi thư mục bằng
  `EASYOS_EXPORT_DIR`. Các bộ kiểm thử tự động đặt `EASYOS_EXPORT_ISO=0` để
  giữ ISO trong OUT_DIR và tránh xuất bản image có fixture kiểm thử.
- Giữ asset nạp CD, giấy phép và mã nguồn tương ứng trong `tools/iso_boot`;
  build bình thường không phụ thuộc tải công cụ qua mạng.
- Trước khi tuyên bố ISO chạy được trên một hypervisor, phải boot kiểm thử
  trên hypervisor đó. VirtualBox dùng Other/Unknown (64-bit), Legacy BIOS,
  bật Long Mode và PAE/NX.

## 9. Quy tắc ngôn ngữ giao diện (i18n)

### 9.1. Nguyên tắc viết message / text

- Mọi chuỗi hiển thị ra giao diện (message, label, thông báo, nút bấm, hướng dẫn) phải viết **tiếng Việt có dấu** (VD: `XÓA`, `TẠO`, `HỆ THỐNG`, `CẦN`). Tuyệt đối không viết tiếng Việt không dấu (VD: `XOA`, `TAO`, `HE THONG`, `CAN`) trong mã nguồn.
- Ngoại lệ duy nhất: **cụm từ xác nhận gõ phải** của trình cài đặt (`XOA BO`, `XOA TAT CA`, `XOA NHANH`) vì đường nhập của trình cài đặt chỉ xử lý ASCII (`to_ascii_uppercase`), không gõ được dấu. Những cụm này giữ viết Latin không dấu và được dịch sang tiếng Anh (`ERASE`, `ERASE ALL`, `QUICK ERASE`) trong gói ngôn ngữ Anh.

### 9.2. Cập nhật gói ngôn ngữ

- Mỗi khi thêm một message/text tiếng Việt mới, phải **cùng lúc**:
  1. Thêm vào `kernel/src/languages/vi.json` với khóa = giá trị (tiếng Việt có dấu là khóa ổn định).
  2. Thêm bản dịch tiếng Anh vào `kernel/src/languages/en.json` cùng khóa, giữ đúng chỗ trống định dạng (`{}`, `{:08X}`...) và phím tắt.
  3. Chạy `rtk proxy python tools/generate_languages.py` để sinh lại `kernel/src/language_data.rs`, rồi `--check` để xác nhận.

### 9.3. Quy tắc CHUNG cho log hệ thống (System Log) — áp dụng toàn diện

- Mọi thông báo ghi vào `log_info`/`log_warn`/`log_error` mà có thể hiển thị trên System Log **phải viết bằng tiếng Việt có dấu** (là key trong gói ngôn ngữ) và **phải được dịch bằng `crate::i18n::tr()` khi hiển thị** trên System Log viewer.
- Không được hardcode tiếng Việt hoặc tiếng Anh trực tiếp vào `log_info`/`log_warn`/`log_error` mà không đi qua gói ngôn ngữ, nếu không System Log sẽ "lộ xộn" (hiện tiếng Việt khi chọn Anh, hoặc tiếng Anh khi chọn Việt).
- **Nội dung log được dịch lúc HIỂN THỊ (render), không phải lúc ghi.** Do ring buffer lưu bytes nguyên bản, dòng log đã ghi trước khi đổi ngôn ngữ giữ nguyên ngôn ngữ lúc phát sinh; chỉ dòng log mới sau khi đổi mới hiển thị ngôn ngữ mới. Đây là hành vi thiết kế (log là lịch sử ghi chép), không phải lỗi, không thể "sửa" dòng log cũ trong RAM.
- Log chẩn đoán kỹ thuật chỉ xuất ra serial (`serial_println`, crash screen) và không hiển thị trên GUI có thể giữ nguyên tiếng Việt, không bắt buộc nhét vào gói ngôn ngữ.
- Các log động chứa tham số runtime (ví dụ địa chỉ IP, tên máy từ gói mạng) không thể dịch trước được, hiển thị nguyên bản, không bắt buộc vào gói ngôn ngữ.

### 9.4. Kiểm tra

- `python tools/generate_languages.py --check` phải pass trước khi commit.
- Test đơn vị `tests/i18n.rs` phải pass.

### 9.5. Qui tắc trước mỗi lần build/xuất .iso: quét và dịch toàn bộ text tiếng Việt sang tiếng Anh

Trước mỗi lần `cargo build` tạo và xuất `easyos.iso` (debug/release, vào `D:\SOFT\ISO\Easy OS`), phải thực hiện theo đúng trình tự:

1. **Quét mã nguồn tìm mọi chuỗi tiếng Việt hiển thị**: quét các file `.rs` (đặc biệt `kernel/src/` và `src/`), tìm mọi chuỗi văn bản hiển thị ra giao diện — message, label, thông báo, nút bấm, hướng dẫn, log hệ thống có thể hiển thị trên GUI (`log_info`/`log_warn`/`log_error`) — được gọi qua `i18n::tr(...)` hoặc truyền trực tiếp vào màn hình.
2. **Bổ sung bản dịch tiếng Anh cho chuỗi còn thiếu**: đối với mỗi chuỗi tiếng Việt tìm được mà chưa có khóa tương ứng trong `kernel/src/languages/en.json`, phải thêm vào `kernel/src/languages/en.json` cùng khóa và bản dịch tiếng Anh. Giữ nguyên chỗ trống định dạng (`{}`, `{:08X}`, …), phím tắt (`[H]`, `[N]`, `[F]`…) và token xác nhận (`XOA BO` ↔ `ERASE`, …). Đường dẫn, tên tệp, mật khẩu, nội dung soạn thảo và ID giao thức **không được dịch**. Không được để giá trị trống trong `en.json`.
3. **Sinh lại tài nguyên ngôn ngữ**: chạy `python tools/generate_languages.py` để sinh lại `kernel/src/language_data.rs` từ hai pack `kernel/src/languages/vi.json` và `kernel/src/languages/en.json`.
4. **Kiểm tra bắt buộc**: chạy `python tools/generate_languages.py --check`. **Phải pass** (đầy đủ khóa, định dạng khớp, `language_data.rs` đồng bộ). Nếu check thất bại (thiếu bản dịch, sai định dạng, `language_data.rs` chưa đồng bộ, v.v.) thì **không được build/xuất .iso**; phải sửa `kernel/src/languages/*.json` và sinh lại cho đến khi pass.
5. **Mới được build và xuất .iso**: chỉ sau khi bước 4 pass thì chạy `cargo build` (hoặc `cargo build --release`) và xuất ISO.

**Quy tắc xuất version giữ nguyên theo §8**: `EasyOS v0.1.iso`, `EasyOS v0.2.iso` … vào `D:\SOFT\ISO\Easy OS`, không ghi đè hoặc xóa ISO cũ; có thể đổi thư mục đích bằng `EASYOS_EXPORT_DIR`; kiểm thử tự động đặt `EASYOS_EXPORT_ISO=0` để giữ ISO trong `OUT_DIR`.

*(Tùy chọn, không bắt buộc): nếu muốn ISO boot mặc định tiếng Anh, build với `--features english-default`. Cả hai ngôn ngữ vẫn được nhúng trong kernel; người dùng sau này vẫn chọn Tiếng Việt/English trong Hệ thống → Ngôn ngữ, hiệu lực ngay.)*

**Trạng thái hiện tại (2026-12-13):** `python tools/generate_languages.py --check` đang thất bại vì 40 chuỗi trong `kernel/src` vẫn chưa có trong hai gói ngôn ngữ, ví dụ: `Hỗ trợ từ xa`, `ID của bạn:`, `Mật khẩu tạm thời:`, `IP LAN:` (remote_desktop.rs), `Đối tượng`, `Tên mới:` (explorer), `(trống)` (dropdown)… Các chuỗi này phải được bổ sung vào `kernel/src/languages/vi.json` và dịch sang tiếng Anh trong `kernel/src/languages/en.json` trước khi build ISO lần sau.
