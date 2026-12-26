#![no_std]
#![no_main]

use core::ffi::c_void;
use core::panic::PanicInfo;
use core::ptr;

type EfiStatus = usize;
type EfiHandle = *mut c_void;

const EFI_SUCCESS: EfiStatus = 0;
const EFI_BOOT_SERVICES_SIGNATURE: u64 = 0x5652_4553_544f_4f42;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

// EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID: 9042a9de-23dc-4a38-96fb-7aded080516a
const GOP_GUID: Guid = Guid {
    data1: 0x9042_a9de,
    data2: 0x23dc,
    data3: 0x4a38,
    data4: [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a],
};

// EFI_LOADED_IMAGE_PROTOCOL_GUID: 5B1B31A1-9562-11d2-8E3F-00A0C969723B
const LOADED_IMAGE_GUID: Guid = Guid {
    data1: 0x5b1b_31a1,
    data2: 0x9562,
    data3: 0x11d2,
    data4: [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
};

// EFI_DEVICE_PATH_PROTOCOL_GUID: 09576e91-6d3f-11d2-8e39-00a0c969723b
const DEVICE_PATH_GUID: Guid = Guid {
    data1: 0x0957_6e91,
    data2: 0x6d3f,
    data3: 0x11d2,
    data4: [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
};

#[repr(C)]
struct TableHeader {
    signature: u64,
    revision: u32,
    header_size: u32,
    crc32: u32,
    reserved: u32,
}

#[repr(C)]
struct SystemTable {
    hdr: TableHeader,
    firmware_vendor: *const u16,
    firmware_revision: u32,
    console_in_handle: EfiHandle,
    con_in: *mut c_void,
    console_out_handle: EfiHandle,
    con_out: *mut c_void,
    standard_error_handle: EfiHandle,
    std_err: *mut c_void,
    runtime_services: *mut c_void,
    boot_services: *mut BootServices,
}

type HandleProtocolFn = unsafe extern "efiapi" fn(
    handle: EfiHandle,
    protocol: *const Guid,
    interface: *mut *mut c_void,
) -> EfiStatus;

type LocateProtocolFn = unsafe extern "efiapi" fn(
    protocol: *const Guid,
    registration: *mut c_void,
    interface: *mut *mut c_void,
) -> EfiStatus;

type LoadImageFn = unsafe extern "efiapi" fn(
    boot_policy: u8,
    parent_image_handle: EfiHandle,
    device_path: *const DevicePathProtocol,
    source_buffer: *const c_void,
    source_size: usize,
    image_handle: *mut EfiHandle,
) -> EfiStatus;

type StartImageFn = unsafe extern "efiapi" fn(
    image_handle: EfiHandle,
    exit_data_size: *mut usize,
    exit_data: *mut *mut u16,
) -> EfiStatus;

#[repr(C)]
struct BootServices {
    hdr: TableHeader,
    // Offsets per UEFI 2.x Spec (each fn ptr is 8 bytes on x86_64):
    _pad1: [usize; 16], // RaiseTPL..FreePool (indices 0..16)
    _pad2: [usize; 3],  // CreateEvent..CloseEvent (16..19)
    _pad3: [usize; 5],  // InstallProtocol..ReinstallProtocol (19..24)
    handle_protocol: HandleProtocolFn, // index 16? Wait - let's use exact offsets via pointer math!
}

// Exact function table indices in EFI_BOOT_SERVICES (after 24-byte TableHeader):
// 0: RaiseTPL, 1: RestoreTPL, 2: AllocatePages, 3: FreePages, 4: GetMemoryMap,
// 5: AllocatePool, 6: FreePool, 7: CreateEvent, 8: SetTimer, 9: WaitForEvent,
// 10: SignalEvent, 11: CloseEvent, 12: CheckEvent, 13: InstallProtocolInterface,
// 14: ReinstallProtocolInterface, 15: UninstallProtocolInterface,
// 16: HandleProtocol, 17: Reserved, 18: RegisterProtocolNotify,
// 19: LocateHandle, 20: LocateDevicePath, 21: InstallConfigurationTable,
// 22: LoadImage, 23: StartImage, 24: Exit, 25: UnloadImage, 26: ExitBootServices,
// 27..36: Misc, 37: LocateProtocol
unsafe fn bs_fn<T>(bs: *mut BootServices, index: usize) -> T {
    let base = (bs as *const u8).add(core::mem::size_of::<TableHeader>()) as *const usize;
    let addr = *base.add(index);
    core::mem::transmute_copy(&addr)
}

#[repr(C)]
struct LoadedImageProtocol {
    revision: u32,
    parent_handle: EfiHandle,
    system_table: *mut SystemTable,
    device_handle: EfiHandle,
    file_path: *const DevicePathProtocol,
}

#[repr(C)]
struct DevicePathProtocol {
    r#type: u8,
    sub_type: u8,
    length: [u8; 2],
}

#[repr(C)]
struct GraphicsOutputProtocol {
    query_mode: *const c_void,
    set_mode: *const c_void,
    blt: *const c_void,
    mode: *const GraphicsOutputMode,
}

#[repr(C)]
struct GraphicsOutputMode {
    max_mode: u32,
    mode: u32,
    info: *const GraphicsOutputModeInfo,
    size_of_info: usize,
    frame_buffer_base: u64,
    frame_buffer_size: usize,
}

#[repr(C)]
struct GraphicsOutputModeInfo {
    version: u32,
    horizontal_resolution: u32,
    vertical_resolution: u32,
    pixel_format: u32, // 0 = RGBX, 1 = BGRX
    pixel_information: [u32; 4],
    pixels_per_scan_line: u32,
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {}
}

#[inline]
fn blend(base: (u8, u8, u8), fg: (u8, u8, u8), alpha: u8) -> (u8, u8, u8) {
    let a = alpha as u16;
    let inv = 255 - a;
    (
        ((fg.0 as u16 * a + base.0 as u16 * inv) / 255) as u8,
        ((fg.1 as u16 * a + base.1 as u16 * inv) / 255) as u8,
        ((fg.2 as u16 * a + base.2 as u16 * inv) / 255) as u8,
    )
}

#[inline]
unsafe fn put_pixel(
    fb: *mut u8,
    fb_len: usize,
    stride: usize,
    is_rgb: bool,
    x: usize,
    y: usize,
    color: (u8, u8, u8),
) {
    let off = (y * stride + x) * 4;
    if off + 3 >= fb_len {
        return;
    }
    if is_rgb {
        *fb.add(off) = color.0;
        *fb.add(off + 1) = color.1;
        *fb.add(off + 2) = color.2;
    } else {
        *fb.add(off) = color.2;
        *fb.add(off + 1) = color.1;
        *fb.add(off + 2) = color.0;
    }
    *fb.add(off + 3) = 0xFF;
}

#[inline]
unsafe fn get_pixel(
    fb: *const u8,
    fb_len: usize,
    stride: usize,
    is_rgb: bool,
    x: usize,
    y: usize,
) -> (u8, u8, u8) {
    let off = (y * stride + x) * 4;
    if off + 3 >= fb_len {
        return (0, 0, 0);
    }
    let b0 = *fb.add(off);
    let b1 = *fb.add(off + 1);
    let b2 = *fb.add(off + 2);
    if is_rgb { (b0, b1, b2) } else { (b2, b1, b0) }
}

/// Công thức bố cục boot logo theo chiều cao màn hình, đồng bộ giữa UEFI GOP và kernel.
/// Logo luôn chiếm ~20–22% chiều cao; không bị giật cỡ khi chuyển từ UEFI sang kernel.
#[derive(Clone, Copy)]
struct BootLayout {
    flower_scale: usize,
    text_scale: usize,
    circle_radius: usize,
    circle_y: usize,
    text_y: usize,
    dot_spacing: isize,
}

impl BootLayout {
    fn for_height(height: usize) -> Self {
        let (flower_scale, text_scale) = if height >= 2000 {
            // 4K / 2160p
            (12, 4)
        } else if height >= 1300 {
            // 1440p
            (8, 3)
        } else if height >= 950 {
            // 1080p
            (6, 2)
        } else {
            // <= 900p
            (4, 1)
        };
        let s = flower_scale;
        let circle_radius = 20 * s;
        let circle_y = (height / 2).saturating_sub(30 * s / 4);
        let text_y = circle_y + circle_radius + (30 * s / 4);
        Self {
            flower_scale,
            text_scale,
            circle_radius,
            circle_y,
            text_y,
            dot_spacing: (24 * s / 4) as isize,
        }
    }

    /// Vị trí dọc của 3 chấm loading (UEFI dùng hằng số 14 thay cho FONT_HEIGHT của kernel).
    fn dots_y(&self) -> usize {
        self.text_y + (14 * self.text_scale) + (24 * self.flower_scale / 4)
    }
}

unsafe fn draw_easyos_splash(gop: *const GraphicsOutputProtocol) {
    if gop.is_null() {
        return;
    }
    let mode = (*gop).mode;
    if mode.is_null() {
        return;
    }
    let info = (*mode).info;
    if info.is_null() {
        return;
    }
    let width = (*info).horizontal_resolution as usize;
    let height = (*info).vertical_resolution as usize;
    let stride = (*info).pixels_per_scan_line as usize;
    let is_rgb = (*info).pixel_format == 0;
    let fb = (*mode).frame_buffer_base as *mut u8;
    let fb_len = (*mode).frame_buffer_size;

    if fb.is_null() || width == 0 || height == 0 || fb_len < height * stride * 4 {
        return;
    }

    // 1. Nền đen tuyền (khớp BOOT_BG trong display.rs)
    let bg_color = (0u8, 0u8, 0u8);
    for y in 0..height {
        for x in 0..width {
            put_pixel(fb, fb_len, stride, is_rgb, x, y, bg_color);
        }
    }

    let layout = BootLayout::for_height(height);
    let center_x = width / 2;
    let circle_x = center_x as isize;
    let circle_y = layout.circle_y as isize;
    let circle_radius = layout.circle_radius as isize;

    // 2. Vòng tròn gradient hồng-tím sau hoa, edge_alpha tan mượt vào nền
    let radius_sq = circle_radius * circle_radius;
    for dy in -circle_radius..=circle_radius {
        for dx in -circle_radius..=circle_radius {
            let dist_sq = dx * dx + dy * dy;
            if dist_sq <= radius_sq {
                let px = circle_x + dx;
                let py = circle_y + dy;
                if px >= 0 && py >= 0 && (px as usize) < width && (py as usize) < height {
                    let t = dist_sq as f32 / radius_sq as f32;
                    // Quầng sáng hồng-tím: tâm hồng sáng (0xFF, 0x5C, 0xA8), rìa tím hồng (0x78, 0x1E, 0x62).
                    let base_r = (0xFFu32 as f32 * (1.0 - t) + 0x78u32 as f32 * t) as u8;
                    let base_g = (0x5Cu32 as f32 * (1.0 - t) + 0x1Eu32 as f32 * t) as u8;
                    let base_b = (0xA8u32 as f32 * (1.0 - t) + 0x62u32 as f32 * t) as u8;
                    // Alpha giảm dần về 0 ở rìa để quầng sáng tan mượt vào nền,
                    // không lộ mép tròn khi chuyển sang kernel.
                    let edge_alpha = ((1.0 - t) * (1.0 - t) * 220.0) as u8;
                    let base = get_pixel(fb, fb_len, stride, is_rgb, px as usize, py as usize);
                    let blended = blend(base, (base_r, base_g, base_b), edge_alpha);
                    put_pixel(fb, fb_len, stride, is_rgb, px as usize, py as usize, blended);
                }
            }
        }
    }

    // 3. Hoa mai 4 cánh Gemini với 4x4 supersampling + nền trong suốt
    let s = layout.flower_scale as i32;
    let draw_radius = 9 * s + 4 * s;
    for py in -draw_radius..=draw_radius {
        for px in -draw_radius..=draw_radius {
            let mut acc_r = 0u32;
            let mut acc_g = 0u32;
            let mut acc_b = 0u32;
            let mut acc_a = 0u32;

            for sy in 0..4i32 {
                let y = py * 8 + sy * 2 - 3;
                let ay = y.unsigned_abs() as i32;
                for sx in 0..4i32 {
                    let x = px * 8 + sx * 2 - 3;
                    let ax = x.unsigned_abs() as i32;
                    let r2 = ax * ax + ay * ay;

                    let (cr, cg, cb, ca) = if r2 <= (14 * s) * (14 * s) {
                        if r2 <= (8 * s) * (8 * s) {
                            (0xFFu32, 0xECu32, 0x70u32, 255u32)
                        } else {
                            (0xFFu32, 0xDFu32, 0x45u32, 255u32)
                        }
                    } else if r2 <= (18 * s) * (18 * s) {
                        (0, 0, 0, 0)
                    } else {
                        let u_i = ax + ay;
                        let v_i = ax.abs_diff(ay) as i32;
                        let du = u_i - 57 * s;
                        let in_petal = du * du + v_i * v_i <= (40 * s) * (40 * s)
                            || (u_i <= 57 * s && v_i * 57 * s <= u_i * 19 * s);
                        if in_petal {
                            let num = (x * 65 - y * 75 + 7200 * s).clamp(0, 14400 * s) as u32;
                            let half = (7200 * s) as u32;
                            if num <= half {
                                let inv = half - num;
                                (
                                    (0x38 * inv + 0x9B * num) / half,
                                    (0x8E * inv + 0x72 * num) / half,
                                    (0xFA * inv + 0xCB * num) / half,
                                    255u32,
                                )
                            } else {
                                let u2 = num - half;
                                let inv = half - u2;
                                (
                                    (0x9B * inv + 0xEC * u2) / half,
                                    (0x72 * inv + 0x58 * u2) / half,
                                    (0xCB * inv + 0x78 * u2) / half,
                                    255u32,
                                )
                            }
                        } else {
                            (0, 0, 0, 0)
                        }
                    };

                    if ca > 0 {
                        acc_r += cr;
                        acc_g += cg;
                        acc_b += cb;
                        acc_a += ca;
                    }
                }
            }

            if acc_a == 0 {
                continue;
            }
            let samples = acc_a / 255;
            let out_r = ((acc_r + samples / 2) / samples) as u8;
            let out_g = ((acc_g + samples / 2) / samples) as u8;
            let out_b = ((acc_b + samples / 2) / samples) as u8;
            let out_a = ((acc_a + 8) / 16) as u8;

            let sx = circle_x + px as isize;
            let sy = circle_y + py as isize;
            if sx >= 0 && sy >= 0 && (sx as usize) < width && (sy as usize) < height {
                let base = get_pixel(fb, fb_len, stride, is_rgb, sx as usize, sy as usize);
                let blended = blend(base, (out_r, out_g, out_b), out_a);
                put_pixel(fb, fb_len, stride, is_rgb, sx as usize, sy as usize, blended);
            }
        }
    }

    // 4. Vẽ 3 chấm tròn loading tĩnh ban đầu bên dưới logo (khớp vị trí với kernel)
    //    Màu tông vàng tươi giống nhụy cánh hoa mai.
    let dots_y = layout.dots_y();
    for i in 0..3isize {
        let scale_f = layout.flower_scale as f32 / 4.0;
        let cx = center_x as isize + (i - 1) * layout.dot_spacing;
        let cy = dots_y as isize + if i == 0 { (-3.0 * scale_f) as isize } else { 0 };
        let r: isize = if i == 0 {
            (5.5 * scale_f) as isize
        } else {
            (4.0 * scale_f) as isize
        };
        let (color, alpha) = if i == 0 {
            ((0xFF, 0xEC, 0x70), 255u8) // Vàng sáng rực (tâm nhụy)
        } else {
            ((0xB8, 0x92, 0x28), 120u8) // Vàng trầm ấm (khi nghỉ)
        };
        for dy in -(r + 2)..=(r + 2) {
            for dx in -(r + 2)..=(r + 2) {
                if dx * dx + dy * dy <= r * r {
                    let px = cx + dx;
                    let py = cy + dy;
                    if px >= 0 && py >= 0 && (px as usize) < width && (py as usize) < height {
                        let base = get_pixel(fb, fb_len, stride, is_rgb, px as usize, py as usize);
                        let blended = blend(base, color, alpha);
                        put_pixel(fb, fb_len, stride, is_rgb, px as usize, py as usize, blended);
                    }
                }
            }
        }
    }
}

/// Tạo DevicePath = [DevicePath của ổ đĩa boot] + [FilePath("\EFI\BOOT\EASYBOOT.EFI")] + [End]
unsafe fn build_target_device_path(
    dev_dp: *const DevicePathProtocol,
    out_buf: &mut [u8; 512],
) -> Option<*const DevicePathProtocol> {
    if dev_dp.is_null() {
        return None;
    }
    let mut pos = 0usize;
    let mut cur = dev_dp as *const u8;
    loop {
        let node = &*(cur as *const DevicePathProtocol);
        let len = u16::from_le_bytes(node.length) as usize;
        if len < 4 {
            return None;
        }
        if node.r#type == 0x7F && node.sub_type == 0xFF {
            break;
        }
        if pos + len + 64 > out_buf.len() {
            return None;
        }
        ptr::copy_nonoverlapping(cur, out_buf.as_mut_ptr().add(pos), len);
        pos += len;
        cur = cur.add(len);
    }

    // Media File Path Node: Type=4 (Media), SubType=4 (File Path)
    const TARGET: &[u16] = &[
        b'\\' as u16, b'E' as u16, b'F' as u16, b'I' as u16,
        b'\\' as u16, b'B' as u16, b'O' as u16, b'O' as u16, b'T' as u16,
        b'\\' as u16, b'E' as u16, b'A' as u16, b'S' as u16, b'Y' as u16,
        b'B' as u16, b'O' as u16, b'O' as u16, b'T' as u16,
        b'.' as u16, b'E' as u16, b'F' as u16, b'I' as u16, 0u16,
    ];
    let fp_len = 4 + TARGET.len() * 2;
    if pos + fp_len + 4 > out_buf.len() {
        return None;
    }
    out_buf[pos] = 0x04;
    out_buf[pos + 1] = 0x04;
    out_buf[pos + 2..pos + 4].copy_from_slice(&(fp_len as u16).to_le_bytes());
    pos += 4;
    for &u in TARGET {
        out_buf[pos..pos + 2].copy_from_slice(&u.to_le_bytes());
        pos += 2;
    }

    // End of Hardware Device Path Node
    out_buf[pos] = 0x7F;
    out_buf[pos + 1] = 0xFF;
    out_buf[pos + 2..pos + 4].copy_from_slice(&4u16.to_le_bytes());

    Some(out_buf.as_ptr() as *const DevicePathProtocol)
}

#[no_mangle]
pub extern "efiapi" fn efi_main(image_handle: EfiHandle, system_table: *mut SystemTable) -> EfiStatus {
    unsafe {
        if system_table.is_null() {
            return 1;
        }
        let bs = (*system_table).boot_services;
        if bs.is_null() || (*bs).hdr.signature != EFI_BOOT_SERVICES_SIGNATURE {
            return 1;
        }

        // 1. Lấy GOP và vẽ logo Easy OS ngay lập tức
        let locate_protocol: LocateProtocolFn = bs_fn(bs, 37);
        let mut gop_ptr: *mut c_void = ptr::null_mut();
        if locate_protocol(&GOP_GUID, ptr::null_mut(), &mut gop_ptr) == EFI_SUCCESS {
            draw_easyos_splash(gop_ptr as *const GraphicsOutputProtocol);
        }

        // 2. Lấy DeviceHandle của ổ đĩa/ISO hiện tại rồi chainload \EFI\BOOT\EASYBOOT.EFI
        let handle_protocol: HandleProtocolFn = bs_fn(bs, 16);
        let mut loaded_img_ptr: *mut c_void = ptr::null_mut();
        let status = handle_protocol(image_handle, &LOADED_IMAGE_GUID, &mut loaded_img_ptr);
        if status != EFI_SUCCESS || loaded_img_ptr.is_null() {
            return status;
        }
        let device_handle = (*(loaded_img_ptr as *const LoadedImageProtocol)).device_handle;

        let mut dev_dp_ptr: *mut c_void = ptr::null_mut();
        let status = handle_protocol(device_handle, &DEVICE_PATH_GUID, &mut dev_dp_ptr);
        if status != EFI_SUCCESS || dev_dp_ptr.is_null() {
            return status;
        }

        let mut dp_buf = [0u8; 512];
        let Some(target_dp) = build_target_device_path(dev_dp_ptr as *const DevicePathProtocol, &mut dp_buf) else {
            return 2;
        };

        let load_image: LoadImageFn = bs_fn(bs, 22);
        let start_image: StartImageFn = bs_fn(bs, 23);

        let mut child_handle: EfiHandle = ptr::null_mut();
        let status = load_image(
            0,
            image_handle,
            target_dp,
            ptr::null(),
            0,
            &mut child_handle,
        );
        if status != EFI_SUCCESS {
            return status;
        }

        let mut exit_size: usize = 0;
        let mut exit_data: *mut u16 = ptr::null_mut();
        start_image(child_handle, &mut exit_size, &mut exit_data)
    }
}
