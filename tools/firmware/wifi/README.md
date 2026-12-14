# Firmware Wi-Fi Tích Hợp Sẵn Trong Easy OS ISO

Thư mục này lưu trữ vi mã nhị phân chính hãng dùng để nhúng sẵn vào nhân & ảnh đĩa `.iso` của Easy OS (giúp người dùng ghi `.iso` ra USB/CD và boot trực tiếp trên laptop là có ngay Wi-Fi, không cần chép tệp thủ công, đồng thời đảm bảo `cargo build` không phụ thuộc mạng theo `AI_RULES.md` §8):

- **`iwlwifi-8265-36.ucode`**
  - **Dòng phần cứng:** Intel Dual Band Wireless-AC 8265 / 8000-series (`8086:24FD`, `iwlwifi` Gen 1 FH Dual-CPU LMAC+UMAC).
  - **Phiên bản upstream (`WHENCE`):** `36.c8e8e144.0` (`release/core33::c8e8e144`).
  - **Kích thước:** `2,432,528` bytes.
  - **SHA-256:** `1336afcd028ed094d1fe33893c84c273bb5711be52970040344a75a12f276d56`.
  - **Nguồn & Giấy phép:** Trích xuất nguyên bản từ kho `kernel-firmware/linux-firmware` (`intel/iwlwifi/iwlwifi-8265-36.ucode`), phân phối lại dưới giấy phép nhị phân chính thức của Intel Corporation (`Redistributable: LICENCE.iwlwifi_firmware` — cho phép phân phối kèm hệ điều hành dưới dạng không sửa đổi).
