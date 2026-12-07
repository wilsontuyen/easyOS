Easy OS language packs / Gói ngôn ngữ Easy OS
============================================

vi.json: Vietnamese (default)
en.json: English

UTF-8 JSON objects use the Vietnamese source message as a stable key.
Edit only the English values in en.json. Keep every key, format placeholder
({}, {:08X}, etc.), keyboard shortcut and the confirmation token XOA BO.
Paths, filenames, passwords, editor contents and protocol IDs are not translated.
Technical diagnostic logs retain their original messages.

Validate and regenerate the embedded Rust resources from the repository root:
  rtk proxy python tools/generate_languages.py
  rtk proxy python tools/generate_languages.py --check

Export a ZIP for translators:
  rtk proxy python tools/generate_languages.py --export Logs/language_export/EasyOS-language-packs.zip

Build with Vietnamese as the default:
  rtk proxy cargo build --offline

Build with English as the default for international testers:
  rtk proxy cargo build --offline --features english-default

Both builds contain both languages. In Easy OS, open:
  Hệ thống / System -> Ngôn ngữ / Language
Select Tiếng Việt or English, then click Apply or press Enter.
The change applies immediately to the current session, including open windows.
Esc cancels. It does not overwrite files or save a language preference to disk.
The build feature controls the default language on the next boot.

These packs are embedded at compile time; they are not disk-loadable plugins.
After changing a JSON file, regenerate resources and rebuild the ISO.

Các bản dịch được nhúng khi biên dịch. Đổi ngôn ngữ có hiệu lực ngay trong
phiên hiện tại, không cần khởi động lại. Tùy chọn không được ghi xuống đĩa.
Dùng tính năng english-default để bản ISO mặc định tiếng Anh khi khởi động.
