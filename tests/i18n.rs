#![allow(dead_code)]
#[path = "../kernel/src/i18n.rs"]
mod i18n;

#[test]
fn switch_resources_format_templates_and_preserve_user_data() {
    use i18n::{language, set_language, tr, Language};
    use std::fmt::Write;
    set_language(Language::Vietnamese);
    assert_eq!(tr("Hệ thống"), "Hệ thống");
    set_language(Language::English);
    assert_eq!(language(), Language::English);
    assert_eq!(tr("Hệ thống"), "System");
    assert_eq!(tr("Ngôn ngữ / Language"), "Language");
    assert_eq!(tr("Đường dẫn quá dài."), "The path is too long.");
    let mut message = String::new();
    tr_write!(message, "Thuộc tính ổ đĩa <{}>", "A1").unwrap();
    assert_eq!(message, "Drive <A1> properties");
    message.clear();
    tr_write!(message, " (NTSTATUS=0x{:08X} ở bước {})", 0xC0000022u32, "LOGIN").unwrap();
    assert_eq!(message, " (NTSTATUS=0xC0000022 at stage LOGIN)");
    let user_path = "<A1>/Thư mục/Máy tính.txt";
    assert_eq!(tr(user_path), user_path);
    assert_eq!(tr("XOA BO"), "XOA BO");
    set_language(Language::Vietnamese);
    message.clear();
    tr_write!(message, "Thuộc tính ổ đĩa <{}>", "A1").unwrap();
    assert_eq!(message, "Thuộc tính ổ đĩa <A1>");
}
