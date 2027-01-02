//! Giao diện desktop cho bie-studio (eframe/egui + rfd).
//! Mở khi chạy `bie-studio` không tham số dòng lệnh.

use crate::model::parse_exe;
use crate::pack::{build_bie, build_bie_adaptive, sign_bie};
use crate::profile::AppProfile;
use bie_format::{self, cap_mask, perms};
use egui::Widget;

pub struct BieStudioGui {
    source_path: Option<String>,
    parsed_exe: Option<crate::model::ExeFile>,
    parse_error: Option<String>,
    caps_vfs: bool,
    caps_ui: bool,
    caps_net: bool,
    pack_error: Option<String>,
    pack_success: Option<String>,
    validate_result: Option<String>,
    /// Thông tin khi người dùng mở một tệp .BIE qua "Chọn tệp nguồn" hoặc kéo-thả.
    bie_info: Option<String>,
    /// Trạng thái ký Ed25519 của tệp .BIE đang xem (từ validate/load trực tiếp).
    bie_signed: Option<bool>,
    /// Đường dẫn tệp .BIE lần cuối được validate (dùng để xác thực chữ ký với .pub).
    bie_validated_path: Option<String>,
    /// Icon RGBA 32x32 trích xuất từ tệp nguồn (nếu có).
    icon_rgba: Option<(u16, u16, Vec<u8>)>,
    log: Vec<String>,
    /// Hồ sơ ứng dụng (.bie-profile) đã tạo hoặc nạp.
    profile: Option<AppProfile>,
    profile_path: Option<String>,
    profile_error: Option<String>,
    /// Chế độ Adaptive: cho phép đóng gói thử khi còn import chưa có ánh xạ ABI.
    adaptive_mode: bool,
    /// Tệp khóa bí mật Ed25519 (.key, 32 byte) đã chọn để ký khi đóng gói.
    sign_key_path: Option<String>,
    sign_key_display: Option<String>,
}

impl Default for BieStudioGui {
    fn default() -> Self {
        Self::new()
    }
}

impl BieStudioGui {
    pub fn new() -> Self {
        Self {
            source_path: None,
            parsed_exe: None,
            parse_error: None,
            caps_vfs: false,
            caps_ui: false,
            caps_net: false,
            pack_error: None,
            pack_success: None,
            validate_result: None,
            bie_info: None,
            icon_rgba: None,
            log: Vec::new(),
            profile: None,
            profile_path: None,
            profile_error: None,
            adaptive_mode: false,
            sign_key_path: None,
            sign_key_display: None,
            bie_signed: None,
            bie_validated_path: None,
        }
    }

    fn log(&mut self, msg: String) {
        self.log.push(msg);
        while self.log.len() > 200 {
            self.log.remove(0);
        }
    }

    /// Trả về `true` nếu có tệp nguồn hợp lệ để đóng gói (không lỗi phân tích, không phải .BIE).
    fn can_pack(&self) -> bool {
        self.parsed_exe.is_some() && self.parse_error.is_none()
    }

    fn choose_source_file(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("PE32 / PE32+ / ELF64 / .BIE", &["exe", "elf", "bie"])
            .pick_file()
        {
            self.load_source(&path);
        }
    }

    fn load_source(&mut self, path: &std::path::Path) {
        self.source_path = Some(path.to_string_lossy().to_string());
        self.pack_error = None;
        self.pack_success = None;
        self.validate_result = None;
        self.bie_info = None;
        self.bie_signed = None;
        self.bie_validated_path = None;
        self.parsed_exe = None;
        self.parse_error = None;

        // Nếu là tệp .BIE (dựa trên phần mở rộng hoặc magic), tự động validate thay vì báo lỗi không phải PE/ELF.
        let is_bie = path.extension().and_then(|e| e.to_str()) == Some("bie")
            || std::fs::read(path).ok().map_or(false, |b| b.starts_with(b"BIE\0"));

        if is_bie {
            match std::fs::read(path) {
                Ok(file) => match bie_format::parse_bie(&file) {
                    Ok(parsed) => {
                        let sha = bie_format::Sha256::hash(&file);
                        let signed = bie_format::ed25519::is_signed(&parsed.header.signature_ed25519);
                        self.bie_signed = Some(signed);
                        self.bie_validated_path = Some(path.to_string_lossy().to_string());
                        self.bie_info = Some(format!(
                            "Tệp .BIE hợp lệ\nKích thước: {} byte\nKiến trúc: {}\nĐiểm vào: 0x{:016X}\nCơ sở: 0x{:016X}\nImage: {} byte\nSections: {} | Imports: {} | Relocs: {}\nCapMask: 0x{:08X}\nSHA-256: {}\nEd25519: {}",
                            file.len(),
                            parsed.header.arch,
                            parsed.header.entry_vaddr,
                            parsed.header.preferred_base,
                            parsed.header.image_size,
                            parsed.section_count,
                            parsed.import_count,
                            parsed.reloc_count,
                            parsed.header.cap_mask,
                            fmt_hex(&sha),
                            if signed { "Đã ký" } else { "Chưa ký" }
                        ));
                        self.log(format!("Tự động validate .BIE OK: {}", path.display()));
                    }
                    Err(e) => {
                        self.parse_error = Some(format!("Tệp .BIE không hợp lệ: {e:?}"));
                        self.log(format!("Validate .BIE thất bại: {e:?}"));
                    }
                },
                Err(e) => {
                    self.parse_error = Some(format!("không đọc được tệp: {e}"));
                    self.log(format!("Lỗi đọc tệp: {e}"));
                }
            }
            return;
        }

        match std::fs::read(path) {
            Ok(bytes) => match parse_exe(&bytes) {
                Ok(exe) => {
                    self.parsed_exe = Some(exe.clone());
                    self.parse_error = None;
                    // Trích xuất icon nếu có
                    self.icon_rgba = exe
                        .icon_rgba
                        .as_ref()
                        .map(|rgba| (32u16, 32u16, rgba.clone()));
                    self.log(format!("Đã phân tích '{}'", path.display()));
                }
                Err(e) => {
                    self.parsed_exe = None;
                    self.parse_error = Some(e);
                    self.log(format!(
                        "Phân tích thất bại: {}",
                        self.parse_error.as_ref().unwrap()
                    ));
                }
            },
            Err(e) => {
                self.parse_error = Some(format!("không đọc được tệp: {e}"));
                self.log(format!("Lỗi đọc tệp: {e}"));
            }
        }
    }

    fn caps_from_checkboxes(&self) -> u32 {
        let mut caps: u32 = 0;
        if self.caps_vfs {
            caps |= cap_mask::VFS;
        }
        if self.caps_ui {
            caps |= cap_mask::UI;
        }
        if self.caps_net {
            caps |= cap_mask::NET;
        }
        caps
    }

    fn pack_to_bie(&mut self) {
        // Xóa kết quả validate / đóng gói cũ để không hiện đồng thời lỗi cũ
        // và thành công mới.
        self.validate_result = None;
        self.pack_error = None;
        self.pack_success = None;
        let Some(exe) = &self.parsed_exe else {
            self.pack_error = Some("Chưa có tệp nguồn để đóng gói.".into());
            return;
        };
        let caps = self.caps_from_checkboxes();
        let pack_result = if self.adaptive_mode {
            build_bie_adaptive(exe, caps)
        } else {
            build_bie(exe, caps).map(|bie| (bie, Vec::new()))
        };
        let (mut bie, fallbacks) = match pack_result {
            Ok(result) => result,
            Err(e) => {
                self.pack_error = Some(format!("Đóng gói thất bại: {e}"));
                self.log(format!("Lỗi đóng gói: {e}"));
                return;
            }
        };
        // Ký Ed25519 nếu người dùng đã chọn khóa bí mật (.key).
        let mut signed = false;
        if let Some(path) = &self.sign_key_path {
            match std::fs::read(path) {
                Ok(sk_bytes) if sk_bytes.len() == 32 => {
                    let mut sk: [u8; 32] = [0; 32];
                    sk.copy_from_slice(&sk_bytes);
                    if let Err(e) = sign_bie(&mut bie, &sk) {
                        self.pack_error = Some(format!("Ký Ed25519 thất bại: {e}"));
                        self.log(format!("Lỗi ký Ed25519: {e}"));
                        return;
                    }
                    signed = true;
                    self.log("Đã ký Ed25519 (tự xác thực OK).".into());
                }
                Ok(_) => {
                    self.pack_error = Some("Khóa bí mật phải đúng 32 byte".into());
                    return;
                }
                Err(e) => {
                    self.pack_error = Some(format!("không đọc khóa ký: {e}"));
                    return;
                }
            }
        }
        // Tự đặt tên tệp xuất là <tên_nguồn>.bie nếu có source_path
        let default_name = self
            .source_path
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("Tệp .BIE", &["bie"])
            .set_file_name(format!("{default_name}.bie"))
            .save_file()
        {
            match std::fs::write(&path, &bie) {
                Ok(()) => match bie_format::parse_bie(&bie) {
                    Ok(parsed) => {
                        let sha = bie_format::Sha256::hash(&bie);
                        let icon_info = bie_format::extract_icon_rgba(&bie)
                            .map(|(w, h, _)| format!("Icon: {w}x{h} RGBA (đã nhúng vào tệp .BIE)\n"))
                            .unwrap_or_default();
                        let mut pack_success = format!(
                            "Đã đóng gói '{}'\nKích thước: {} byte\nSHA-256: {}\nSections: {} | Imports: {} | Relocs: {} | CapMask: 0x{:08X}\n{icon_info}Tự xác thực qua bie_format::parse_bie(): OK",
                            path.display(),
                            bie.len(),
                            fmt_hex(&sha),
                            parsed.section_count,
                            parsed.import_count,
                            parsed.reloc_count,
                            parsed.header.cap_mask
                        );
                        if signed {
                            pack_success.push_str("\nEd25519: Đã ký (tự xác thực OK)");
                        }
                        if !fallbacks.is_empty() {
                            pack_success.push_str(&format!(
                                "\n\nCẢNH BÁO Adaptive: {} hàm nhập chưa có ánh xạ ABI đã được gán service_id=0x00FF (fn_id tăng dần) và sẽ nhận E_UNSUPPORTED sạch tại runtime (không crash):\n  - {}",
                                fallbacks.len(),
                                fallbacks.join("\n  - ")
                            ));
                            self.log(format!(
                                "CẢNH BÁO Adaptive: {} hàm nhập gán fallback: {}",
                                fallbacks.len(),
                                fallbacks.join(", ")
                            ));
                        }
                        self.pack_success = Some(pack_success);
                        self.log(format!("Đóng gói thành công: {}", path.display()));
                            }
                            Err(e) => {
                                self.pack_error = Some(format!("Tự xác thực thất bại: {e:?}"));
                                self.log(format!("Tự xác thực thất bại: {e:?}"));
                            }
                        },
                        Err(e) => {
                            self.pack_error = Some(format!("không ghi tệp: {e}"));
                            self.log(format!("Lỗi ghi tệp: {e}"));
                        }
			}
		}
    }

    fn validate_bie(&mut self) {
        // Xóa kết quả đóng gói cũ để chỉ hiển thị kết quả mới nhất.
        self.pack_error = None;
        self.pack_success = None;
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Tệp .BIE", &["bie"])
            .pick_file()
        else {
            return;
        };
        match std::fs::read(&path) {
            Ok(file) => match bie_format::parse_bie(&file) {
                Ok(parsed) => {
                    let sha = bie_format::Sha256::hash(&file);
                    let signed = bie_format::ed25519::is_signed(&parsed.header.signature_ed25519);
                    self.bie_signed = Some(signed);
                    self.bie_validated_path = Some(path.to_string_lossy().to_string());
                    self.validate_result = Some(format!(
                        "HỢP LỆ\nKích thước: {} byte\nKiến trúc: {}\nĐiểm vào: 0x{:016X}\nCơ sở: 0x{:016X}\nImage: {} byte\nSections: {} | Imports: {} | Relocs: {}\nCapMask: 0x{:08X}\nSHA-256: {}\nEd25519: {}",
                        file.len(),
                        parsed.header.arch,
                        parsed.header.entry_vaddr,
                        parsed.header.preferred_base,
                        parsed.header.image_size,
                        parsed.section_count,
                        parsed.import_count,
                        parsed.reloc_count,
                        parsed.header.cap_mask,
                        fmt_hex(&sha),
                        if signed { "Đã ký" } else { "Chưa ký" }
                    ));
                    self.log(format!("Validate OK: {}", path.display()));
                }
                Err(e) => {
                    self.validate_result = Some(format!("KHÔNG HỢP LỆ: {e:?}"));
                    self.log(format!("Validate thất bại: {e:?}"));
                }
            },
            Err(e) => {
                self.validate_result = Some(format!("không đọc được tệp: {e}"));
                self.log(format!("Lỗi đọc tệp validate: {e}"));
            }
        }
    }

    /// Xác thực chữ ký Ed25519 của tệp .BIE lần cuối được kiểm tra với khóa công khai (.pub) người dùng chọn.
    fn verify_signature(&mut self, pub_path: &std::path::Path) {
        let Some(bie_path) = &self.bie_validated_path else {
            self.validate_result = Some(
                "Chưa có tệp .BIE để xác thực (mở hoặc kiểm tra tệp .BIE trước).".into(),
            );
            return;
        };
        let Ok(pub_bytes) = std::fs::read(pub_path) else {
            self.validate_result = Some(format!("không đọc '{}'", pub_path.display()));
            return;
        };
        let Ok(pk) = <[u8; 32]>::try_from(pub_bytes) else {
            self.validate_result = Some("khóa công khai phải đúng 32 byte".into());
            return;
        };
        let Ok(file) = std::fs::read(bie_path) else {
            self.validate_result =
                Some(format!("không đọc lại tệp .BIE '{}'", bie_path));
            return;
        };
        match bie_format::ed25519::verify_bie(&file, &pk) {
            Ok(()) => {
                self.validate_result = Some("Ed25519: HỢP LỆ".into());
                self.log(format!("Xác thực chữ ký OK: {}", pub_path.display()));
            }
            Err(e) => {
                self.validate_result = Some(format!("Ed25519: KHÔNG HỢP LỆ ({e:?})"));
                self.log(format!("Xác thực chữ ký thất bại: {e:?}"));
            }
        }
    }

    fn create_profile_from_source(&mut self) {
        self.profile_error = None;
        let Some(exe) = &self.parsed_exe else {
            self.profile_error = Some("Chưa có tệp nguồn để tạo hồ sơ.".into());
            return;
        };
        let name = self
            .source_path
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("ứng dụng");
        self.profile = Some(AppProfile::from_exe(name, exe));
        self.profile_path = None;
        self.log(format!(
            "Tạo hồ sơ từ '{}' ({} import tĩnh)",
            name,
            self.profile.as_ref().unwrap().static_imports.len()
        ));
    }

    fn load_profile_file(&mut self) {
        self.profile_error = None;
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Hồ sơ .bie-profile.json", &["json"])
            .pick_file()
        else {
            return;
        };
        match AppProfile::load_from_file(&path) {
            Ok(profile) => {
                self.profile = Some(profile);
                self.profile_path = Some(path.to_string_lossy().to_string());
                self.log(format!("Nạp hồ sơ: {}", path.display()));
            }
            Err(e) => {
                self.profile_error = Some(format!("không nạp hồ sơ: {e}"));
                self.log(format!("Lỗi nạp hồ sơ: {e}"));
            }
        }
    }

    fn save_profile_to_file(&mut self) {
        let Some(profile) = &self.profile else {
            self.profile_error = Some("Chưa có hồ sơ để lưu.".into());
            return;
        };
        let default_name = self
            .profile_path
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_stem())
            .and_then(|s| s.to_str())
            .map(|s| s.strip_suffix(".bie-profile").unwrap_or(s))
            .unwrap_or("profile");
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("Hồ sơ .bie-profile.json", &["json"])
            .set_file_name(format!("{default_name}.bie-profile.json"))
            .save_file()
        {
            match profile.save_to_file(&path) {
                Ok(()) => {
                    self.profile_path = Some(path.to_string_lossy().to_string());
                    self.log(format!("Lưu hồ sơ: {}", path.display()));
                }
                Err(e) => {
                    self.profile_error = Some(format!("không lưu hồ sơ: {e}"));
                    self.log(format!("Lỗi lưu hồ sơ: {e}"));
                }
            }
        }
    }

    fn clear_profile(&mut self) {
        self.profile = None;
        self.profile_path = None;
        self.profile_error = None;
    }

    /// Gộp một tệp trace / Nhật ký hệ thống (.txt/.log) vào hồ sơ hiện tại
    /// qua `parse_trace_file()` + `AppProfile::merge_session()`.
    fn merge_trace_log(&mut self) {
        self.profile_error = None;
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Nhật ký / Trace", &["txt", "log"])
            .pick_file()
        else {
            return;
        };
        let Some(profile) = &mut self.profile else {
            self.profile_error = Some("Chưa có hồ sơ để gộp trace.".into());
            return;
        };
        match crate::profile::parse_trace_file(&path.to_string_lossy()) {
            Ok((apis, resources)) => {
                let (new_apis, new_resources) = profile.merge_session(&apis, &resources);
                // Đọc sessions_count sau merge_session để in tổng số phiên mới.
                let sessions_count = profile.sessions_count;
                self.log(format!(
                    "Đã gộp trace '{}': API mới {}, Tài nguyên mới {}, tổng phiên {}",
                    path.display(),
                    new_apis,
                    new_resources,
                    sessions_count
                ));
            }
            Err(e) => {
                self.profile_error = Some(format!("không đọc tệp trace '{}': {e}", path.display()));
                self.log(format!("Lỗi gộp trace: {e}"));
            }
        }
    }
}

impl eframe::App for BieStudioGui {
    fn update(&mut self, ctx: &eframe::egui::Context, _frame: &mut eframe::Frame) {
        ctx.set_visuals(eframe::egui::Visuals::dark());

        // Kéo-thả tệp vào cửa sổ
        let hovered = ctx.input(|i| i.raw.dropped_files.clone());
        for file in &hovered {
            if let Some(path) = &file.path {
                self.load_source(path);
            }
        }

        // ===== Thanh công cụ trên cùng (luôn hiển thị, không bị cuộn) =====
        eframe::egui::TopBottomPanel::top("top_panel").show(ctx, |ui| {
            ui.heading("bie-studio — Easy OS .BIE Toolchain");
            ui.separator();

            // --- Chọn tệp nguồn ---
            ui.horizontal(|ui| {
                if ui.button("📁 Chọn tệp nguồn").clicked() {
                    self.choose_source_file();
                }
                ui.label("Kéo-thả tệp vào cửa sổ cũng được.");
                // Hiển thị icon 32x32 nếu có
                if let Some((w, h, rgba)) = &self.icon_rgba {
                    let color_image =
                        egui::ColorImage::from_rgba_unmultiplied([*w as usize, *h as usize], rgba);
                    let texture = ctx.load_texture("source_icon", color_image, Default::default());
                    ui.add(egui::Image::new(&texture).fit_to_original_size(1.0));
                }
                if let Some(p) = &self.source_path {
                    ui.label(p.as_str());
                }
            });

            // --- Chọn khóa ký Ed25519 (dùng khi đóng gói) ---
            ui.horizontal(|ui| {
                if ui.button("🔑 Chọn khóa ký (.key)").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Khóa Ed25519", &["key"])
                        .pick_file()
                    {
                        self.sign_key_path = Some(path.to_string_lossy().to_string());
                        self.sign_key_display =
                            path.file_name().and_then(|s| s.to_str()).map(|s| s.to_owned());
                        self.log(format!("Đã chọn khóa ký: {}", path.display()));
                    }
                }
                if let Some(path) = &self.sign_key_path {
                    ui.label(format!(
                        "Khóa: {}",
                        self.sign_key_display
                            .as_deref()
                            .unwrap_or(path.as_str())
                    ));
                    if ui
                        .button("✕")
                        .on_hover_text("Bỏ chọn khóa ký (đóng gói sẽ không ký)")
                        .clicked()
                    {
                        self.sign_key_path = None;
                        self.sign_key_display = None;
                        self.log("Đã bỏ chọn khóa ký.".into());
                    }
                }
            });

            // --- Cảnh báo .NET (CLR/MSIL) ---
            if let Some(exe) = &self.parsed_exe {
                if exe.is_dotnet {
                    ui.separator();
                    ui.colored_label(
                        eframe::egui::Color32::from_rgb(255, 165, 0),
                        "⚠ Cảnh báo: Ứng dụng .NET (CLR/MSIL) — Easy OS chưa có .NET Runtime, không thể chạy trực tiếp.",
                    );
                }
            }

            // --- Tóm tắt kết quả phân tích ---
            if let Some(exe) = &self.parsed_exe {
                ui.separator();
                ui.label(format!(
                    "Định dạng: {} | Kiến trúc: {} | Điểm vào: 0x{:016X} | Cơ sở: 0x{:016X} | Image: {} byte | Sections: {} | Imports: {} | Relocs: {}",
                    exe.format.name(),
                    exe.arch,
                    exe.entry_vaddr,
                    exe.preferred_base,
                    exe.image_size,
                    exe.sections.len(),
                    exe.imports.len(),
                    exe.relocs.len(),
                ));
            }

            if let Some(e) = &self.parse_error {
                ui.colored_label(eframe::egui::Color32::RED, format!("Lỗi phân tích: {e}"));
            }

            // --- Thông tin .BIE khi mở trực tiếp tệp .BIE ---
            if let Some(info) = &self.bie_info {
                ui.separator();
                ui.label(info);
            }

        });

        // ===== Phần chính cuộn được: bảng section / import / reloc =====
        eframe::egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(exe) = &self.parsed_exe {
                // Bảng section
                ui.separator();
                ui.label(format!("Bảng section ({}):", exe.sections.len()));
                eframe::egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .show(ui, |ui| {
                        eframe::egui::Grid::new("section_grid")
                            .striped(true)
                            .show(ui, |ui| {
                                ui.label("Tên");
                                ui.label("VAddr");
                                ui.label("Kích thước");
                                ui.label("Quyền");
                                ui.label("Trạng thái");
                                ui.end_row();
                                for sec in &exe.sections {
                                    let wx = sec.perms & perms::WRITE != 0
                                        && sec.perms & perms::EXEC != 0;
                                    let perms_str = format!(
                                        "{}{}{}",
                                        if sec.perms & perms::READ != 0 {
                                            "R"
                                        } else {
                                            "-"
                                        },
                                        if sec.perms & perms::WRITE != 0 {
                                            "W"
                                        } else {
                                            "-"
                                        },
                                        if sec.perms & perms::EXEC != 0 {
                                            "X"
                                        } else {
                                            "-"
                                        },
                                    );
                                    ui.label(&sec.name);
                                    ui.label(format!("0x{:016X}", sec.vaddr));
                                    ui.label(format!("{}", sec.vsize));
                                    ui.label(&perms_str);
                                    if wx {
                                        ui.colored_label(
                                            eframe::egui::Color32::RED,
                                            "⚠ W^X vi phạm",
                                        );
                                    } else {
                                        ui.label("OK");
                                    }
                                    ui.end_row();
                                }
                            });
                    });

                // Bảng import
                if !exe.imports.is_empty() {
                    ui.separator();
                    ui.label(format!("Bảng import ({}):", exe.imports.len()));
                    eframe::egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .show(ui, |ui| {
                            for imp in &exe.imports {
                                ui.label(format!(
                                    "{}!{} (conv={}, patch=0x{:016X})",
                                    imp.dll, imp.name, imp.call_conv, imp.patch_vaddr
                                ));
                            }
                        });
                }

                // Bảng reloc
                if !exe.relocs.is_empty() {
                    ui.separator();
                    ui.label(format!("Bảng reloc ({}):", exe.relocs.len()));
                    eframe::egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .show(ui, |ui| {
                            for rel in &exe.relocs {
                                ui.label(format!(
                                    "offset=0x{:016X} ty={}",
                                    rel.offset, rel.ty
                                ));
                            }
                        });
                }
            }

                // ===== Thước đo độ hoàn thiện hồ sơ (Profile Maturity Meter) =====
                egui::CollapsingHeader::new("Thước đo độ hoàn thiện hồ sơ (Profile Maturity Meter)")
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("Tạo hồ sơ từ nguồn").clicked() {
                                self.create_profile_from_source();
                            }
                            if ui.button("Nạp hồ sơ .json").clicked() {
                                self.load_profile_file();
                            }
                            if self.profile.is_some() {
                                if ui.button("Gộp trace / Nhật ký").clicked() {
                                    self.merge_trace_log();
                                }
                                if ui.button("Lưu hồ sơ").clicked() {
                                    self.save_profile_to_file();
                                }
                                if ui.button("Xóa hồ sơ").clicked() {
                                    self.clear_profile();
                                }
                            } else {
                                ui.add_enabled(false, egui::Button::new("Gộp trace / Nhật ký"));
                                ui.add_enabled(false, egui::Button::new("Lưu hồ sơ"));
                                ui.add_enabled(false, egui::Button::new("Xóa hồ sơ"));
                            }
                        });
                        if let Some(e) = &self.profile_error {
                            ui.colored_label(eframe::egui::Color32::RED, format!("Lỗi hồ sơ: {e}"));
                        }
                        if let Some(profile) = &self.profile {
                            let report = profile.maturity();
                            ui.separator();
                            egui::ProgressBar::new(report.score as f32 / 100.0)
                                .desired_width(300.0)
                                .show_percentage()
                                .ui(ui);
                            ui.horizontal(|ui| {
                                ui.label(format!("Điểm: {}%  ", report.score));
                                ui.label(format!("Mức: {}", report.rating.label_vi()));
                            });
                            ui.horizontal(|ui| {
                                ui.label(format!(
                                    "Phiên đã học: {} | Ổn định (liên tiếp): {}",
                                    profile.sessions_count, profile.stable_sessions
                                ));
                                ui.label(format!(
                                    "Tỉ lệ ánh xạ ABI: {}/{} ({}%)",
                                    report.mapped_apis, report.total_apis, report.mapping_ratio
                                ));
                            });
                            if !profile.unmapped_apis.is_empty() {
                                ui.label("API còn thiếu ánh xạ ABI (cần học bổ sung):");
                                egui::ScrollArea::vertical()
                                    .max_height(100.0)
                                    .show(ui, |ui| {
                                        for api in &profile.unmapped_apis {
                                            ui.label(format!("  • {api}"));
                                        }
                                    });
                            }
                            ui.label("Khuyến nghị:");
                            egui::ScrollArea::vertical()
                                .max_height(80.0)
                                .show(ui, |ui| {
                                    for rec in &report.recommendations {
                                        ui.label(format!("  • {rec}"));
                                    }
                                });
                        } else {
                            ui.label("Chưa có hồ sơ. Tạo từ tệp nguồn hoặc nạp tệp .bie-profile.json.");
                        }
                    });
        });

        // ===== Điều khiển & Nhật ký bên dưới (luôn hiển thị, không bị che) =====
        eframe::egui::TopBottomPanel::bottom("bottom_panel")
            .resizable(true)
            .show(ctx, |ui| {
                ui.separator();

                // --- Quyền Zero-Trust ---
                ui.label("Quyền Zero-Trust:");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.caps_vfs, "VFS");
                    ui.checkbox(&mut self.caps_ui, "UI");
                    ui.checkbox(&mut self.caps_net, "Net");
                });
                if self.profile.is_some() {
                    if ui.button("Áp quyền từ hồ sơ").clicked() {
                        let caps = self.profile.as_ref().unwrap().recommended_cap_mask();
                        self.caps_vfs = caps & cap_mask::VFS != 0;
                        self.caps_ui = caps & cap_mask::UI != 0;
                        self.caps_net = caps & cap_mask::NET != 0;
                        self.log(format!(
                            "Áp quyền từ hồ sơ: cap_mask = 0x{:08X}",
                            caps
                        ));
                    }
                } else {
                    ui.add_enabled(false, egui::Button::new("Áp quyền từ hồ sơ"));
                }
                ui.checkbox(
                    &mut self.adaptive_mode,
                    "Chế độ Adaptive (cho phép đóng gói thử khi còn API thiếu)",
                );

                // --- Nút Đóng gói / Kiểm tra ---
                ui.horizontal(|ui| {
                    let pack_enabled = self.can_pack();
                    if ui
                        .add_enabled(
                            pack_enabled,
                            eframe::egui::Button::new("📦 Đóng gói sang .BIE"),
                        )
                        .clicked()
                    {
                        self.pack_to_bie();
                    }
                    if !pack_enabled {
                        ui.label("(chọn tệp nguồn hợp lệ để bật)");
                    }
                    if ui.button("🔍 Kiểm tra tệp .BIE").clicked() {
                        self.validate_bie();
                    }
                    if self.bie_validated_path.is_some() {
                        if ui.button("🔐 Xác thực chữ ký (.pub)").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("Khóa công khai Ed25519", &["pub"])
                                .pick_file()
                            {
                                self.verify_signature(&path);
                            }
                        }
                    }
                });

                // --- Kết quả Đóng gói / Kiểm tra (luôn chỉ hiển thị kết quả mới nhất) ---
                ui.separator();
                eframe::egui::ScrollArea::vertical()
                    .id_salt("result_scroll")
                    .max_height(110.0)
                    .show(ui, |ui| {
                        if let Some(e) = &self.pack_error {
                            ui.colored_label(eframe::egui::Color32::RED, e);
                        }
                        if let Some(s) = &self.pack_success {
                            ui.colored_label(eframe::egui::Color32::GREEN, s);
                        }
                        if let Some(r) = &self.validate_result {
                            let color =
                                if r.starts_with("HỢP LỆ") || r == "Ed25519: HỢP LỆ" {
                                    eframe::egui::Color32::GREEN
                                } else {
                                    eframe::egui::Color32::RED
                                };
                            ui.colored_label(color, r);
                        }
                    });

                // --- Nhật ký ---
                ui.separator();
                ui.label("Nhật ký:");
                eframe::egui::ScrollArea::vertical()
                    .max_height(72.0)
                    .show(ui, |ui| {
                        for entry in &self.log {
                            ui.label(entry);
                        }
                    });
            });
    }
}

/// Mã hoá bytes thành chuỗi hex viết thường.
fn fmt_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}
