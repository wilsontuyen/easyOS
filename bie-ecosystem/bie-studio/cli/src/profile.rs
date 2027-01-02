//! Hồ sơ ứng dụng (`.bie-profile.json`) và Thước đo độ hoàn thiện hồ sơ
//! (Profile Maturity Meter) — Chặng 10D-2.
//!
//! Tuần tự hóa/giải tuần tự hóa JSON tự viết bằng `std` (không thêm dependency),
//! chạy được trên Windows, Linux và macOS.

use std::{fs, io, path::Path};

use bie_format::{cap_mask, service};
use crate::model::{ExeFile, resolve_abi_spec};

/// Đánh giá mức chín của hồ sơ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaturityRating {
    /// < 50%: cần học nhiều, chưa khuyến khích đóng gói .BIE.
    Thap,
    /// 50–84%: đã có bản đồ phần lớn API, cần hoàn thiện các hàm còn thiếu.
    TrungBinh,
    /// 85–100%: đủ chín để đóng gói .BIE và chạy trên Easy OS.
    SanSang,
}

impl MaturityRating {
    pub fn label_vi(self) -> &'static str {
        match self {
            MaturityRating::Thap => "Thấp",
            MaturityRating::TrungBinh => "Trung bình",
            MaturityRating::SanSang => "Sẵn sàng",
        }
    }
    #[allow(dead_code)] // dùng cho hiển thị tiếng Anh trong bản build sau
    pub fn label_en(self) -> &'static str {
        match self {
            MaturityRating::Thap => "Low",
            MaturityRating::TrungBinh => "Medium",
            MaturityRating::SanSang => "Ready",
        }
    }
}

/// Báo cáo thước đo độ hoàn thiện hồ sơ (0..=100%).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaturityReport {
    /// Tổng điểm (0..=100): ánh xạ ABI 60% + độ chín phiên học 40%.
    pub score: u8,
    /// Tỉ lệ API đã có ánh xạ ABI (0..=100).
    pub mapping_ratio: u8,
    pub mapped_apis: usize,
    pub total_apis: usize,
    pub sessions_count: u32,
    pub stable_sessions: u32,
    pub rating: MaturityRating,
    /// Danh sách khuyến nghị cụ thể (API chưa ánh xạ, phiên học còn thiếu…).
    pub recommendations: Vec<String>,
}

/// Hồ sơ một ứng dụng nguồn, tích lũy qua nhiều phiên học.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppProfile {
    pub app_name: String,
    pub source_format: String,
    pub sessions_count: u32,
    /// Số phiên liên tiếp không phát sinh API mới.
    pub stable_sessions: u32,
    pub static_imports: Vec<String>,
    pub observed_apis: Vec<String>,
    pub observed_resources: Vec<String>,
    pub unmapped_apis: Vec<String>,
}

impl AppProfile {
    /// Khởi tạo hồ sơ từ kết quả phân tích tĩnh của tệp thực thi.
    /// Danh sách `static_imports` là các chuỗi `"DLL!Fn"` trích từ `exe.imports`;
    /// các import chưa có bản ánh xạ trong `resolve_abi_spec` vào `unmapped_apis`.
    pub fn from_exe(app_name: &str, exe: &ExeFile) -> Self {
        let mut static_imports: Vec<String> = Vec::new();
        for imp in &exe.imports {
            // Import ELF có thể để trống dll (chỉ tên hàm): không ghép dấu "!" ở đầu.
            let entry = if imp.dll.is_empty() {
                imp.name.clone()
            } else {
                format!("{}!{}", imp.dll, imp.name)
            };
            if !static_imports.contains(&entry) {
                static_imports.push(entry);
            }
        }
        let unmapped_apis: Vec<String> = static_imports
            .iter()
            .filter(|api| resolve_abi_spec(api).is_none())
            .cloned()
            .collect();
        Self {
            app_name: app_name.to_string(),
            source_format: exe.format.name().to_string(),
            sessions_count: 0,
            stable_sessions: 0,
            static_imports: static_imports.clone(),
            observed_apis: static_imports,
            observed_resources: Vec::new(),
            unmapped_apis,
        }
    }

    /// Cộng dồn một phiên học mới (từ trace động hoặc nhập tay).
    /// Trả về `(new_apis, new_resources)` — số API và tài nguyên thực sự thêm
    /// mới sau khi lọc trùng — để CLI in chính xác.
    /// - Tăng `sessions_count`; phiên không phát sinh API mới tăng
    ///   `stable_sessions`, ngược lại đặt `stable_sessions` về 0 (độ ổn định
    ///   là "liên tiếp").
    /// - Tính lại `unmapped_apis` theo `resolve_abi_spec`.
    pub fn merge_session(&mut self, apis: &[String], resources: &[String]) -> (usize, usize) {
        let mut new_apis = 0usize;
        for api in apis {
            if !self.observed_apis.iter().any(|a| a == api) {
                self.observed_apis.push(api.clone());
                new_apis += 1;
            }
        }
        let mut new_resources = 0usize;
        for resource in resources {
            if !self.observed_resources.iter().any(|r| r == resource) {
                self.observed_resources.push(resource.clone());
                new_resources += 1;
            }
        }
        self.sessions_count += 1;
        if new_apis == 0 {
            self.stable_sessions += 1;
        } else {
            self.stable_sessions = 0;
        }
        self.unmapped_apis = self
            .observed_apis
            .iter()
            .filter(|api| resolve_abi_spec(api).is_none())
            .cloned()
            .collect();
        (new_apis, new_resources)
    }

    /// Đề xuất `cap_mask` Zero-Trust từ các API đã quan sát: chỉ bật bit VFS /
    /// UI / NET nếu ứng dụng thực sự gọi ít nhất một hàm của dịch vụ đó
    /// (theo `resolve_abi_spec`). `easy.sys` và `easy.mem` không cần bit trong
    /// `cap_mask` (luôn được sandbox cho phép).
    pub fn recommended_cap_mask(&self) -> u32 {
        let mut caps: u32 = 0;
        for api in &self.observed_apis {
            let Some((service_id, _fn_id)) = resolve_abi_spec(api) else {
                continue;
            };
            match service_id {
                service::EASY_VFS => caps |= cap_mask::VFS,
                service::EASY_UI => caps |= cap_mask::UI,
                service::EASY_NET => caps |= cap_mask::NET,
                _ => {}
            }
        }
        caps
    }

    /// Tính báo cáo thước đo độ hoàn thiện hồ sơ.
    pub fn maturity(&self) -> MaturityReport {
        let total = self.observed_apis.len();
        let unmapped = self.unmapped_apis.len();
        let mapped = total.saturating_sub(unmapped);
        let mapping_ratio = if total == 0 {
            100u8
        } else {
            (mapped as u32 * 100 / total as u32) as u8
        };

        // Điểm độ chín phiên học (0..=100):
        //  - tỉ lệ phiên ổn định: tối đa 50 điểm
        //  - số phiên học (đầy điểm tại 5 phiên): tối đa 50 điểm
        let session_score = if self.sessions_count == 0 {
            0u8
        } else {
            let stability = (self.stable_sessions as f64 / self.sessions_count as f64) * 50.0;
            let count = (self.sessions_count.min(5) as f64 / 5.0) * 50.0;
            (stability + count).round().clamp(0.0, 100.0) as u8
        };

        let score = ((mapping_ratio as f64 * 0.6) + (session_score as f64 * 0.4))
            .round()
            .clamp(0.0, 100.0) as u8;

        let rating = if score < 50 {
            MaturityRating::Thap
        } else if score < 85 {
            MaturityRating::TrungBinh
        } else {
            MaturityRating::SanSang
        };

        let mut recommendations = Vec::new();
        for api in &self.unmapped_apis {
            recommendations.push(format!(
                "Chưa có ánh xạ ABI: {} — cần bổ sung bản đồ trong bie-studio (model::resolve_abi_spec)",
                api
            ));
        }
        if self.sessions_count < 3 {
            recommendations.push(format!(
                "Cần học thêm phiên thực thi (hiện {} phiên, khuyên dành ≥ 3 phiên bao gồm các nhánh ít dùng)",
                self.sessions_count
            ));
        }
        if self.sessions_count > 0 && self.stable_sessions == 0 {
            recommendations.push(
                "Cuối mỗi phiên vẫn phát sinh API mới — cần chạy thêm các kịch bản dùng ít đến"
                    .to_string(),
            );
        }
        if rating == MaturityRating::SanSang && unmapped == 0 {
            recommendations.push(
                "Hồ sơ đủ chín để đóng gói .BIE và chạy trên Easy OS (cap_mask đã khai báo)."
                    .to_string(),
            );
        }
        if recommendations.is_empty() {
            recommendations.push(
                "Khuyến nghị: kiểm tra lại danh sách import tĩnh và chạy ít nhất một phiên trace."
                    .to_string(),
            );
        }

        MaturityReport {
            score,
            mapping_ratio,
            mapped_apis: mapped,
            total_apis: total,
            sessions_count: self.sessions_count,
            stable_sessions: self.stable_sessions,
            rating,
            recommendations,
        }
    }

    /// Lưu hồ sơ ra tệp `.bie-profile.json` (UTF-8).
    pub fn save_to_file(&self, path: &Path) -> io::Result<()> {
        let json = to_json_string(self);
        fs::write(path, json)
    }

    /// Đọc hồ sơ từ tệp `.bie-profile.json`.
    pub fn load_from_file(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        from_json_string(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

// ---------------------------------------------------------------------------
// Lệnh CLI của nhóm `profile` (duyệt từ `main.rs`).
// ---------------------------------------------------------------------------

/// `bie-studio profile init <input> -o <profile.json>`
pub fn init_command(args: &[&str]) -> Result<(), String> {
    let (input, output) = parse_init_args(args)?;
    let bytes = fs::read(&input)
        .map_err(|e| format!("không đọc được tệp đầu vào '{input}': {e}"))?;
    let exe = crate::model::parse_exe(&bytes)?;
    let name = std::path::Path::new(&input)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(input.as_str());
    let profile = AppProfile::from_exe(name, &exe);
    profile.save_to_file(Path::new(&output)).map_err(|e| {
        format!("không lưu hồ sơ ra '{output}': {e}")
    })?;
    println!("Đã khởi tạo hồ sơ từ '{input}' -> '{output}'");
    show_profile_summary(&profile);
    Ok(())
}

/// `bie-studio profile merge <profile.json> [--api <dll!fn>]... [--resource <item>]... [--trace <file.txt>]`
pub fn merge_command(args: &[&str]) -> Result<(), String> {
    let mut i = 0;
    let mut profile_path: Option<String> = None;
    let mut apis: Vec<String> = Vec::new();
    let mut resources: Vec<String> = Vec::new();
    let mut trace_path: Option<String> = None;
    while i < args.len() {
        match args[i] {
            "--api" => {
                apis.push(next_value(args, &mut i, "--api")?);
                i += 2;
            }
            "--resource" => {
                resources.push(next_value(args, &mut i, "--resource")?);
                i += 2;
            }
            "--trace" => {
                trace_path = Some(next_value(args, &mut i, "--trace")?);
                i += 2;
            }
            arg if !arg.starts_with('-') => {
                profile_path = Some(arg.to_string());
                i += 1;
            }
            _ => return Err(format!("tham số không xác định: {}", args[i])),
        }
    }
    let profile_path = match profile_path {
        Some(p) => p,
        None => return Err("thiếu <profile.json>".into()),
    };

    let mut profile = AppProfile::load_from_file(Path::new(&profile_path)).map_err(|e| {
        format!("không tải hồ sơ '{profile_path}': {e}")
    })?;

    if let Some(path) = trace_path {
        let (trace_apis, trace_resources) = parse_trace_file(&path).map_err(|e| {
            format!("không đọc tệp trace '{path}': {e}")
        })?;
        apis.extend(trace_apis);
        resources.extend(trace_resources);
    }

    let (new_apis, new_resources) = profile.merge_session(&apis, &resources);
    profile.save_to_file(Path::new(&profile_path)).map_err(|e| {
        format!("không lưu hồ sơ '{profile_path}': {e}")
    })?;
    println!("Đã gộp phiên học vào '{profile_path}'");
    println!(
        "  API mới: {} | Tài nguyên mới: {} | Tổng phiên: {}",
        new_apis, new_resources, profile.sessions_count
    );
    show_maturity_summary(&profile.maturity());
    Ok(())
}

/// `bie-studio profile status <profile.json>`
pub fn status_command(args: &[&str]) -> Result<(), String> {
    if args.is_empty() {
        return Err("thiếu <profile.json>".into());
    }
    let profile = AppProfile::load_from_file(Path::new(args[0])).map_err(|e| {
        format!("không tải hồ sơ '{}': {}", args[0], e)
    })?;
    show_profile_summary(&profile);
    Ok(())
}

fn parse_init_args(args: &[&str]) -> Result<(String, String), String> {
    let mut input: Option<String> = None;
    let mut output: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-o" {
            output = Some(
                args.get(i + 1)
                    .ok_or("-o cần <profile.json>")?
                    .to_string(),
            );
            i += 2;
        } else if input.is_none() {
            input = Some(args[i].to_string());
            i += 1;
        } else {
            return Err(format!("tham số không xác định: {}", args[i]));
        }
    }
    let input = input.ok_or("thiếu <input> (tệp PE/ELF/Mach-O)")?;
    let output = output.ok_or("thiếu -o <profile.json>")?;
    Ok((input, output))
}

fn next_value(args: &[&str], i: &mut usize, flag: &str) -> Result<String, String> {
    args.get(*i + 1)
        .copied()
        .ok_or_else(|| format!("thiếu giá trị cho tham số {flag}"))
        .map(|s| s.to_string())
}

/// Phân tích một dòng trace (thuần khử, không đọc tệp), dùng để unit test.
/// Trả về `(apis, resources)` tìm được trong dòng đó:
/// - `API: dll!fn` → một api
/// - `RES: <item>` → một resource
/// - Dòng Nhật ký hệ thống Easy OS chứa `[BIE-FALLBACK]` kèm mẫu
///   `(service=0xXXXX, fn=0xYYYY)` → `"FALLBACK!0xXXXX:0xYYYY"` vào apis,
///   để người dùng theo dõi qua `unmapped_apis` và học bổ sung sau.
/// Các dòng trống / bình luận (`#`) trả về hai mảng rỗng.
fn parse_trace_str(line: &str) -> (Vec<String>, Vec<String>) {
    let mut apis = Vec::new();
    let mut resources = Vec::new();
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return (apis, resources);
    }
    if let Some(rest) = trimmed.strip_prefix("API:") {
        let api = rest.trim();
        if !api.is_empty() {
            apis.push(api.to_string());
        }
        return (apis, resources);
    }
    if let Some(rest) = trimmed.strip_prefix("RES:") {
        let res = rest.trim();
        if !res.is_empty() {
            resources.push(res.to_string());
        }
        return (apis, resources);
    }
    if trimmed.contains("[BIE-FALLBACK]") {
        if let (Some(svc), Some(fnc)) = (
            hex_u16_after(trimmed, "service=0x"),
            hex_u16_after(trimmed, "fn=0x"),
        ) {
            apis.push(format!("FALLBACK!0x{svc:04X}:0x{fnc:04X}"));
        }
    }
    (apis, resources)
}

/// Đọc tệp trace: mỗi dòng `API: dll!fn` hoặc `RES: <item>`; cộng dồn kết quả
/// phân tích từng dòng qua `parse_trace_str()`. Các dòng trống / bình luận bị
/// bỏ qua.
pub(crate) fn parse_trace_file(path: &str) -> Result<(Vec<String>, Vec<String>), io::Error> {
    use std::io::{BufRead, BufReader};
    let file = fs::File::open(path)?;
    let reader = BufReader::new(file);
    let mut apis = Vec::new();
    let mut resources = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let (line_apis, line_resources) = parse_trace_str(&line);
        apis.extend(line_apis);
        resources.extend(line_resources);
    }
    Ok((apis, resources))
}

/// Trích xuất số hex 16-bit ngay sau `prefix` (ví dụ `service=0x` trong
/// `"... (service=0x0003, fn=0x0007) ..."`), dừng ở ký tự đầu không phải hex.
fn hex_u16_after(line: &str, prefix: &str) -> Option<u16> {
    let start = line.find(prefix)? + prefix.len();
    let rest = &line[start..];
    let end = rest.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(rest.len());
    u16::from_str_radix(&rest[..end], 16).ok()
}

/// Hiển thị tóm tắt hồ sơ (dùng cho `init` / `status`).
fn show_profile_summary(profile: &AppProfile) {
    let report = profile.maturity();
    println!("================ Hồ sơ ứng dụng (.bie-profile) ================");
    println!("Ứng dụng: {}", profile.app_name);
    println!("Định dạng nguồn: {}", profile.source_format);
    println!(
        "Phiên đã học: {} | phiên ổn định liên tiếp (không phát sinh API mới): {}",
        profile.sessions_count, profile.stable_sessions
    );
    println!(
        "Import tĩnh: {} | API đã quan sát: {} | Tài nguyên đã quan sát: {}",
        profile.static_imports.len(),
        profile.observed_apis.len(),
        profile.observed_resources.len()
    );
    println!("--------------------------------------------------------------");
    show_maturity_summary(&report);
    if !profile.unmapped_apis.is_empty() {
        println!("--------------------------------------------------------------");
        println!("Danh sách API cần học bổ sung (chưa có ánh xạ ABI):");
        for api in &profile.unmapped_apis {
            println!("  - {api}");
        }
    }
    println!("--------------------------------------------------------------");
    println!("Khuyến nghị:");
    for rec in &report.recommendations {
        println!("  * {rec}");
    }
    println!("==============================================================");
}

/// Hiển thị thanh tiến độ Maturity Meter.
fn show_maturity_summary(report: &MaturityReport) {
    const BAR_WIDTH: usize = 30;
    let filled = (report.score as usize).saturating_mul(BAR_WIDTH) / 100;
    let empty = BAR_WIDTH.saturating_sub(filled);
    let bar = format!("{}{}", "=".repeat(filled), "-".repeat(empty));
    println!(
        "Thước đo độ hoàn thiện hồ sơ: [{bar}] {}% {}",
        report.score,
        report.rating.label_vi()
    );
    println!(
        "  Tỉ lệ API đã ánh xạ ABI: {mapped}/{total} ({ratio}%) (trọng số 60% trong tổng điểm)",
        mapped = report.mapped_apis,
        total = report.total_apis,
        ratio = report.mapping_ratio
    );
    println!(
        "  Độ chín phiên học: {} phiên đã học, {} phiên ổn định liên tiếp (trọng số 40% trong tổng điểm)",
        report.sessions_count, report.stable_sessions
    );
}

/// ---------- JSON tối giản (chỉ những gì hồ sơ cần, chỉ std) ----------

#[derive(Clone, Debug, PartialEq, Eq)]
enum JsonValue {
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
    U32(u32),
}

struct JsonParser<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self { Self { s, i: 0 } }

    fn ws(&mut self) {
        while self.i < self.s.len() && self.s.as_bytes()[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.as_bytes().get(self.i).copied()
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.ws();
        match self.peek() {
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(c) if c.is_ascii_digit() || c == b'-' => self.parse_number(),
            Some(c) => Err(format!(
                "ký tự JSON không hợp lệ: {}",
                c as char
            )),
            None => Err("JSON hết chuỗi không mong đợi".to_string()),
        }
    }

    /// Đọc chuỗi JSON, duyệt ký tự UTF-8 chuẩn (không đẩy từng byte thành char).
    fn parse_string(&mut self) -> Result<String, String> {
        debug_assert_eq!(self.peek(), Some(b'"'));
        self.i += 1; // bỏ dấu mở
        let mut out = String::new();
        loop {
            let Some(ch) = self.s[self.i..].chars().next() else {
                return Err("chuỗi JSON chưa kết thúc".to_string());
            };
            self.i += ch.len_utf8();
            match ch {
                '"' => return Ok(out),
                '\\' => {
                    let Some(esc) = self.s[self.i..].chars().next() else {
                        return Err("escape chuỗi chưa kết thúc".to_string());
                    };
                    self.i += esc.len_utf8();
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{0008}'),
                        'f' => out.push('\u{000C}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let hex = self
                                .s
                                .get(self.i..self.i + 4)
                                .ok_or("escape unicode thiếu chữ số")?;
                            let code =
                                u32::from_str_radix(hex, 16).map_err(|_| "escape unicode sai")?;
                            out.push(
                                std::char::from_u32(code)
                                    .ok_or("mã unicode không hợp lệ")?,
                            );
                            self.i += 4;
                        }
                        other => return Err(format!("escape không hỗ trợ: {other}")),
                    }
                }
                other => out.push(other),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        debug_assert_eq!(self.peek(), Some(b'['));
        self.i += 1; // '['
        let mut v = Vec::new();
        loop {
            self.ws();
            match self.peek() {
                Some(b']') => {
                    self.i += 1;
                    return Ok(JsonValue::Array(v));
                }
                Some(_) => v.push(self.parse_value()?),
                None => return Err("mảng JSON chưa kết thúc".to_string()),
            }
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b']') => {}
                Some(_) => return Err("mảng JSON phải có phẩy hoặc ngoặc đóng".to_string()),
                None => return Err("mảng JSON chưa kết thúc".to_string()),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        debug_assert_eq!(self.peek(), Some(b'{'));
        self.i += 1; // '{'
        let mut v = Vec::new();
        loop {
            self.ws();
            match self.peek() {
                Some(b'}') => {
                    self.i += 1;
                    return Ok(JsonValue::Object(v));
                }
                Some(_) => {}
                None => return Err("đối tượng JSON chưa kết thúc".to_string()),
            }
            let key = self.parse_string()?;
            self.ws();
            match self.peek() {
                Some(b':') => self.i += 1,
                Some(_) => {
                    return Err("đối tượng JSON phải có hai chấm sau khóa".to_string());
                }
                None => return Err("đối tượng JSON chưa kết thúc".to_string()),
            }
            let val = self.parse_value()?;
            v.push((key, val));
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b'}') => {}
                Some(_) => {
                    return Err("đối tượng JSON phải có phẩy hoặc ngoặc nhọn đóng".to_string());
                }
                None => return Err("đối tượng JSON chưa kết thúc".to_string()),
            }
        }
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        while self.i < self.s.len() && self.s.as_bytes()[self.i].is_ascii_digit() {
            self.i += 1;
        }
        let n: u32 = self.s[start..self.i]
            .parse()
            .map_err(|_| "số không hợp lệ")?;
        Ok(JsonValue::U32(n))
    }

    fn object_get<'b>(
        &'b self,
        obj: &'b [(String, JsonValue)],
        key: &str,
    ) -> Option<&'b JsonValue> {
        obj.iter().find_map(|(k, v)| if k == key { Some(v) } else { None })
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn json_string(s: &str) -> String {
    format!("\"{}\"", json_escape(s))
}

fn json_array_of_strings(items: &[String]) -> String {
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&json_string(item));
    }
    out.push(']');
    out
}

fn to_json_string(profile: &AppProfile) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!("  \"app_name\": {},\n", json_string(&profile.app_name)));
    out.push_str(&format!(
        "  \"source_format\": {},\n",
        json_string(&profile.source_format)
    ));
    out.push_str(&format!("  \"sessions_count\": {},\n", profile.sessions_count));
    out.push_str(&format!(
        "  \"stable_sessions\": {},\n",
        profile.stable_sessions
    ));
    out.push_str(&format!(
        "  \"static_imports\": {},\n",
        json_array_of_strings(&profile.static_imports)
    ));
    out.push_str(&format!(
        "  \"observed_apis\": {},\n",
        json_array_of_strings(&profile.observed_apis)
    ));
    out.push_str(&format!(
        "  \"observed_resources\": {},\n",
        json_array_of_strings(&profile.observed_resources)
    ));
    out.push_str(&format!(
        "  \"unmapped_apis\": {}\n",
        json_array_of_strings(&profile.unmapped_apis)
    ));
    out.push_str("}\n");
    out
}

fn from_json_string(text: &str) -> Result<AppProfile, String> {
    let mut parser = JsonParser::new(text);
    let root = parser.parse_value()?;
    let JsonValue::Object(obj) = root else {
        return Err("gốc JSON phải là đối tượng".to_string());
    };

    let get_str = |obj: &[(String, JsonValue)], key: &str| -> String {
        parser.object_get(obj, key).and_then(|v| match v {
            JsonValue::String(s) => Some(s.clone()),
            _ => None,
        }).unwrap_or_default()
    };
    let get_u32 = |obj: &[(String, JsonValue)], key: &str| -> u32 {
        parser.object_get(obj, key).and_then(|v| match v {
            JsonValue::U32(n) => Some(*n),
            JsonValue::String(s) => s.parse().ok(),
            _ => None,
        }).unwrap_or(0)
    };
    let get_strings = |obj: &[(String, JsonValue)], key: &str| -> Vec<String> {
        match parser.object_get(obj, key) {
            Some(JsonValue::Array(items)) => items.iter().filter_map(|v| match v {
                JsonValue::String(s) => Some(s.clone()),
                _ => None,
            }).collect(),
            _ => Vec::new(),
        }
    };

    Ok(AppProfile {
        app_name: get_str(&obj, "app_name"),
        source_format: get_str(&obj, "source_format"),
        sessions_count: get_u32(&obj, "sessions_count"),
        stable_sessions: get_u32(&obj, "stable_sessions"),
        static_imports: get_strings(&obj, "static_imports"),
        observed_apis: get_strings(&obj, "observed_apis"),
        observed_resources: get_strings(&obj, "observed_resources"),
        unmapped_apis: get_strings(&obj, "unmapped_apis"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ExeFormat;
    use bie_format::call_conv;

    fn make_exe() -> ExeFile {
        ExeFile {
            format: ExeFormat::Pe32Plus,
            arch: bie_format::BieArch::X86_64,
            entry_vaddr: 0x401000,
            preferred_base: 0x400000,
            image_size: 0x1000,
            sections: Vec::new(),
            imports: vec![
                crate::model::ExeImport {
                    dll: "KERNEL32.DLL".to_string(),
                    name: "CreateFileW".to_string(),
                    patch_vaddr: 0,
                    call_conv: 1,
                },
                crate::model::ExeImport {
                    dll: "USER32.DLL".to_string(),
                    name: "MessageBoxW".to_string(),
                    patch_vaddr: 0,
                    call_conv: 1,
                },
                crate::model::ExeImport {
                    dll: "WS2_32.DLL".to_string(),
                    name: "gethostbyname".to_string(),
                    patch_vaddr: 0,
                    call_conv: 1,
                },
            ],
            relocs: Vec::new(),
            is_dotnet: false,
            icon_rgba: None,
        }
    }

    #[test]
    fn from_exe_classifies_unmapped_apis() {
        let exe = make_exe();
        let profile = AppProfile::from_exe("Hỗ trợ từ xa.exe", &exe);
        assert_eq!(profile.app_name, "Hỗ trợ từ xa.exe");
        assert_eq!(profile.source_format, "PE32+");
        assert_eq!(profile.sessions_count, 0);
        assert_eq!(
            profile.static_imports,
            vec!["KERNEL32.DLL!CreateFileW", "USER32.DLL!MessageBoxW", "WS2_32.DLL!gethostbyname"]
        );
        assert_eq!(profile.observed_apis, profile.static_imports);
        assert_eq!(profile.unmapped_apis, vec!["WS2_32.DLL!gethostbyname"]);
    }

    #[test]
    fn from_exe_elf_import_with_empty_dll_is_mapped() {
        // Import ELF có dll rỗng (chỉ tên hàm): không ghép dấu "!" ở đầu,
        // và hàm ExitProcess đã có ánh xạ qua kernel32 -> không rơi vào unmapped_apis.
        let exe = ExeFile {
            format: ExeFormat::Elf64,
            arch: bie_format::BieArch::X86_64,
            entry_vaddr: 0x401000,
            preferred_base: 0x400000,
            image_size: 0x1000,
            sections: Vec::new(),
            imports: vec![crate::model::ExeImport {
                dll: "".to_string(),
                name: "ExitProcess".to_string(),
                patch_vaddr: 0,
                call_conv: call_conv::SYSV64,
            }],
            relocs: Vec::new(),
            is_dotnet: false,
            icon_rgba: None,
        };
        let profile = AppProfile::from_exe("app.elf", &exe);
        assert_eq!(profile.static_imports, vec!["ExitProcess"]);
        assert_eq!(profile.observed_apis, vec!["ExitProcess"]);
        assert!(profile.unmapped_apis.is_empty());
    }

    #[test]
    fn merge_session_returns_new_counts_and_tracks_stability() {
        let mut profile = AppProfile::from_exe("demo.exe", &make_exe());
        // Phiên có API mới: sessions_count +1, stable_sessions reset về 0.
        let (na, nr) = profile.merge_session(
            &["KERNEL32.DLL!WriteFile".to_string()],
            &["HKEY_CURRENT_USER\\Run".to_string()],
        );
        assert_eq!((na, nr), (1, 1));
        assert_eq!(profile.sessions_count, 1);
        assert_eq!(profile.stable_sessions, 0);
        assert!(profile.observed_resources.contains(&"HKEY_CURRENT_USER\\Run".to_string()));
        assert_eq!(profile.unmapped_apis.len(), 1); // chỉ còn WS2_32.DLL!gethostbyname

        // Phiên không có API mới: stable_sessions +1, new counts = 0.
        let (na, nr) = profile.merge_session(&[], &[]);
        assert_eq!((na, nr), (0, 0));
        assert_eq!(profile.sessions_count, 2);
        assert_eq!(profile.stable_sessions, 1);

        // Trùng api không tính mới.
        let (na, nr) = profile.merge_session(
            &["KERNEL32.DLL!CreateFileW".to_string()],
            &[],
        );
        assert_eq!((na, nr), (0, 0));
        assert_eq!(profile.sessions_count, 3);
        assert_eq!(profile.stable_sessions, 2);
    }

    #[test]
    fn maturity_score_and_rating() {
        // Tất cả mapped + ổn định -> Sẵn sàng (>= 85).
        let mut ready = AppProfile::from_exe("demo.exe", &make_exe());
        ready.unmapped_apis.clear();
        ready.sessions_count = 5;
        ready.stable_sessions = 5;
        let report = ready.maturity();
        assert_eq!(report.mapping_ratio, 100);
        assert_eq!(report.rating, MaturityRating::SanSang);
        assert!(report.score >= 85, "score = {}", report.score);

        // Có khuyến nghị cho API chưa ánh xạ.
        let report = AppProfile::from_exe("demo.exe", &make_exe()).maturity();
        assert!(report
            .recommendations
            .iter()
            .any(|r| r.contains("WS2_32.DLL!gethostbyname")));
    }

    #[test]
    fn json_round_trip_including_vietnamese_name() {
        let mut profile = AppProfile::from_exe("Hỗ trợ từ xa.exe", &make_exe());
        profile.sessions_count = 2;
        profile.stable_sessions = 1;
        profile.unmapped_apis.clear();
        let json = to_json_string(&profile);
        let reparsed = from_json_string(&json).expect("JSON phải parse lại được");
        assert_eq!(reparsed, profile);
        assert_eq!(reparsed.app_name, "Hỗ trợ từ xa.exe");

        // Trường sparse thiếu các trường con không làm hỏng (mặc định).
        let sparse = "{\"app_name\":\"x\"}";
        let parsed = from_json_string(sparse).expect("JSON sparse phải parse được");
        assert_eq!(parsed.app_name, "x");
        assert_eq!(parsed.sessions_count, 0);
        assert!(parsed.static_imports.is_empty());
    }

    #[test]
    fn json_escape_handles_quotes_and_backslash() {
        let profile = AppProfile::from_exe(r#"say "hi"\end.exe"#, &make_exe());
        let json = to_json_string(&profile);
        let back = from_json_string(&json).expect("escape round trip");
        assert_eq!(back.app_name, r#"say "hi"\end.exe"#);
    }

    #[test]
    fn recommended_cap_mask_bat_bit_dich_vu_duoc_su_dung() {
        let mut profile = AppProfile::from_exe("demo.exe", &make_exe());
        // CreateFileW (easy.vfs) + MessageBoxW (easy.ui); gethostbyname chưa ánh xạ → bỏ qua.
        assert_eq!(profile.recommended_cap_mask(), cap_mask::VFS | cap_mask::UI);

        // ExitProcess (easy.sys, không cần bit) + ReadFile (easy.vfs, đã có bit).
        profile.merge_session(
            &[
                "KERNEL32.DLL!ExitProcess".to_string(),
                "KERNEL32.DLL!ReadFile".to_string(),
            ],
            &[],
        );
        assert_eq!(profile.recommended_cap_mask(), cap_mask::VFS | cap_mask::UI);

        // Dòng FALLBACK (từ [BIE-FALLBACK]) không qua resolve_abi_spec → không bật bit NET.
        profile.merge_session(&["FALLBACK!0x0005:0x0001".to_string()], &[]);
        assert_eq!(profile.recommended_cap_mask(), cap_mask::VFS | cap_mask::UI);

        // WS2_32.DLL!connect đã được ánh xạ sang easy.net (fn_id=6) → bật bit NET.
        profile.merge_session(&["WS2_32.DLL!connect".to_string()], &[]);
        assert_eq!(
            profile.recommended_cap_mask(),
            cap_mask::VFS | cap_mask::UI | cap_mask::NET
        );
    }

    #[test]
    fn parse_trace_str_api_res_va_comment() {
        let (apis, res) = parse_trace_str("API: KERNEL32.DLL!CreateFileW");
        assert_eq!(apis, vec!["KERNEL32.DLL!CreateFileW"]);
        assert!(res.is_empty());

        let (apis, res) = parse_trace_str("RES: HKEY_CURRENT_USER\\Run");
        assert!(apis.is_empty());
        assert_eq!(res, vec![r"HKEY_CURRENT_USER\Run"]);

        let (apis, res) = parse_trace_str("# bình luận");
        assert!(apis.is_empty() && res.is_empty());
        let (apis, res) = parse_trace_str("   ");
        assert!(apis.is_empty() && res.is_empty());
    }

    #[test]
    fn parse_trace_str_bie_fallback() {
        let line = "[BIE-FALLBACK] PID=42 gọi ABI chưa hỗ trợ (service=0x0003, fn=0x0007) — đề xuất đưa vào bie-studio Sandbox để học bổ sung";
        let (apis, _res) = parse_trace_str(line);
        assert_eq!(apis, vec!["FALLBACK!0x0003:0x0007"]);

        // Hex đủ 1 chữ số cũng nhận được (vẫn cần dấu [BIE-FALLBACK]).
        let (apis, _res) = parse_trace_str("[BIE-FALLBACK] x (service=0x3, fn=0xA) y");
        assert_eq!(apis, vec!["FALLBACK!0x0003:0x000A"]);

        // Không có mẫu service/fn -> không thêm api nào.
        let (apis, _res) = parse_trace_str("[BIE-FALLBACK] PID=42 gọi ABI chưa hỗ trợ");
        assert!(apis.is_empty());

        // Số hex nằm ở cuối dòng vẫn bắt được (không cần ký tự ngăn cách sau).
        let (apis, _res) = parse_trace_str("[BIE-FALLBACK] service=0x0003, fn=0x0007");
        assert_eq!(apis, vec!["FALLBACK!0x0003:0x0007"]);
    }
}
