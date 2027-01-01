//! Driver UART 16550 tu viet cho cong COM1 (0x3F8), thay the `uart_16550`.
//! Nguyen tac: khong bao giu duoc treo vo han boot vi cong COM1 thuc su khong
//! co mat (LSR tra ve 0x00 hoac 0xFF). Moi viec cho thanh ghi co gioi han
//! 10_000 vong; neu het han dat `SERIAL_READY = false` va bo qua xuat serial.
//!
//! Xuat serial chi duoc bat khi bật feature `serial-log` (mac dinh tat);
//! `isolation-self-test` va `context-self-test` tu bung `serial-log`. Trong
//! build mac dinh va --release, `serial_print!` / `serial_println!` duoc bien
//! dich thanh no-op (khong ghi ra COM1); chi `emergency_println!` (panic /
//! Double Fault) van duoc phep xuat serial neu cong san sang.

use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

#[cfg(feature = "serial-log")]
use core::fmt::Write;
#[cfg(feature = "serial-log")]
use x86_64::instructions::port::Port;

/// Cong COM1. Chi duoc su dung khi bat feature `serial-log`.
#[cfg(feature = "serial-log")]
const COM1: u16 = 0x3F8;
/// Dich offset thanh ghi trong khung UART (theo COM1).
#[cfg(feature = "serial-log")]
const REG_DATA: u16 = 0x00; // TX/RX (DLAB=0), bo chia baud thap (DLAB=1)
#[cfg(feature = "serial-log")]
const REG_IER: u16 = 0x01;  // IER / bo chia baud cao (DLAB=1)
#[cfg(feature = "serial-log")]
const REG_FCR: u16 = 0x02;  // FCR (vi)
#[cfg(feature = "serial-log")]
const REG_LCR: u16 = 0x03;  // LCR
#[cfg(feature = "serial-log")]
const REG_MCR: u16 = 0x04;  // MCR
#[cfg(feature = "serial-log")]
const REG_LSR: u16 = 0x05;  // LSR (doc)

/// Cong COM1 da qua test loopback va an toan de xuat (`false` = bo qua serial,
/// khong treo boot neu may khong noi cong COM vat ly).
pub static SERIAL_READY: AtomicBool = AtomicBool::new(false);
/// Khoa dung cho xuat serial (tranh ghi xen chan tu nhieu noi dung).
pub static SERIAL_LOCK: Mutex<()> = Mutex::new(());

/// Gioi han vong cho khi cho co cong (tranh treo vo han neu cong khong co mat).
#[cfg(feature = "serial-log")]
const UART_POLL_LIMIT: usize = 10_000;

#[macro_export]
macro_rules! emergency_println {
    ($fmt:expr $(, $arg:expr)* $(,)?) => {
        $crate::serial::emergency_print(format_args!(concat!($fmt, "\n") $(, $arg)*))
    };
}

#[cfg(feature = "serial-log")]
#[macro_export]
macro_rules! serial_print {
    ($($arg:tt)*) => {
        $crate::serial::_print(format_args!($($arg)*))
    };
}

#[cfg(feature = "serial-log")]
#[macro_export]
macro_rules! serial_println {
    () => ($crate::serial_print!("\n"));
    ($fmt:expr) => ($crate::serial_print!(concat!($fmt, "\n")));
    ($fmt:expr, $($arg:tt)*) => ($crate::serial_print!(
        concat!($fmt, "\n"), $($arg)*));
}

/// Build mac dinh va --release: tat toan bo xuat serial COM1.
/// `serial_print!` / `serial_println!` duoc bien dich thanh no-op, khong ghi
/// gi ra cong Serial. Ngoai tru: `emergency_println!` van duoc phep xuat serial
/// neu cong san sang (dung khi panic / Double Fault).
#[cfg(not(feature = "serial-log"))]
#[macro_export]
macro_rules! serial_print {
    ($($arg:tt)*) => {{}};
}

#[cfg(not(feature = "serial-log"))]
#[macro_export]
macro_rules! serial_println {
    ($($arg:tt)*) => {{}};
}

/// Tao doi tuong `Port` cua mot thanh ghi UART o COM1.
#[cfg(feature = "serial-log")]
#[inline]
fn uart_port(offset: u16) -> Port<u8> {
    unsafe { Port::new(COM1 + offset) }
}

/// Doc 1 byte tu thanh ghi LSR (0x3FD).
#[cfg(feature = "serial-log")]
#[inline]
fn read_lsr() -> u8 {
    unsafe { uart_port(REG_LSR).read() }
}

/// Viet 1 byte vao cong du lieu (0x3F8).
#[cfg(feature = "serial-log")]
#[inline]
fn write_data(byte: u8) {
    unsafe { uart_port(REG_DATA).write(byte); }
}

/// Doc 1 byte tu cong du lieu (0x3F8).
#[cfg(feature = "serial-log")]
#[inline]
fn read_data() -> u8 {
    unsafe { uart_port(REG_DATA).read() }
}

/// Khoi tao COM1: 38400 baud, 8N1, bat FIFO, chay test loopback.
/// Neu thanh cong dat `SERIAL_READY = true`; neu that boi dat `false` va bo qua
/// toan bo xuat serial de khong treo boot cua kernel.
/// Chi duoc chay khi bat feature `serial-log`; trong build mac dinh / --release
/// lam no-op de khong tac dong vao cong COM1.
#[cfg(feature = "serial-log")]
pub fn init() {
    let mut lcr = uart_port(REG_LCR);

    // Buoc 1a: Tat toan ngat UART (IER = 0, khi DLAB = 0) truoc khi cau hinh baud rate.
    unsafe { uart_port(REG_IER).write(0x00); }
    // Buoc 1b: DLAB = 1 de truy cap bo chia baud.
    unsafe { lcr.write(0x80); }
    // 38400 baud: divisor = 115200 / 38400 = 3 (byte thap 0x03, byte cao 0x00).
    unsafe { uart_port(REG_DATA).write(0x03); }
    unsafe { uart_port(REG_IER).write(0x00); } // <-- thêm lại dòng này (DLH = 0 khi DLAB = 1)
    // Buoc 2: LCR = 0x03 (8 bit, khong parity, 1 stop bit, DLAB = 0).
    unsafe { lcr.write(0x03); }
    // Buoc 3: Bat FIFO (0xC7: bat FIFO + xoa RX/TX FIFO + ngung cua 14 byte).
    unsafe { uart_port(REG_FCR).write(0xC7); }

    // Buoc 4: Test loopback — mo bit loopback (MCR = 0x1E), gui 0xAE vao cong
    // du lieu, doc lai toi da 10_000 lan; khop 0xAE = cong o hoat dong.
    let mut ok = false;
    {
        let mut mcr = uart_port(REG_MCR);
        unsafe { mcr.write(0x1E); } // loopback | OUT1 | RTS | DTR
        unsafe { write_data(0xAE); }
        for _ in 0..UART_POLL_LIMIT {
            core::hint::spin_loop();
            if read_lsr() & 0x01 != 0 && read_data() == 0xAE {
                ok = true;
                break;
            }
        }
        unsafe { mcr.write(0x0F); } // tat loopback, biet RTS/DTR/OUT1/OUT2
    }

    SERIAL_READY.store(ok, Ordering::SeqCst);
    if ok {
        serial_println!("[SERIAL] COM1 san sang (loopback test OK, 38400 8N1)");
    } else {
        serial_println!("[SERIAL] COM1 khong tra loi - bo qua xuat serial de khong treo boot");
    }
}

/// Build mac dinh / --release: serial tat, `init()` lam no-op de khong tac dong
/// vao cong COM1 va khong treo boot tren may khong noi cong vat ly.
#[cfg(not(feature = "serial-log"))]
pub fn init() {}

/// Viet 1 byte ra COM1 neu cong san sang. Neu het han cho hoac `LSR == 0xFF`
/// (cong khong co mat / dong bo bi bo) thi tat `SERIAL_READY` va bo qua — khong
/// bao giu treo vo han o day.
#[cfg(feature = "serial-log")]
fn serial_write_byte(byte: u8) {
    if !SERIAL_READY.load(Ordering::Relaxed) {
        return;
    }
    for _ in 0..UART_POLL_LIMIT {
        let lsr = read_lsr();
        if lsr == 0xFF {
            // Cong khong co mat: ngung xuat de khoi treo boot.
            SERIAL_READY.store(false, Ordering::SeqCst);
            return;
        }
        if lsr & 0x20 != 0 {
            // THRE (Transmit Holding Register Empty) -> co the viet.
            write_data(byte);
            return;
        }
    }
    // Het thoi gian cho: coi cong da mat.
    SERIAL_READY.store(false, Ordering::SeqCst);
}

/// Build mac dinh / --release: serial tat, viet 1 byte lam no-op.
/// `emergency_print` van duoc goi nhung khong ghi gi ra COM1 o day.
#[cfg(not(feature = "serial-log"))]
fn serial_write_byte(_byte: u8) {}

/// Gui mot chuoi duoi dang `Arguments` ra COM1 (dung cho `serial_print!` /
/// `serial_println!`). Dinh dang vao bo dem ngan tren stack de thoi gian
/// duoc bao ve boi `SERIAL_LOCK` it nhat. Chi duoc goi khi bat `serial-log`.
#[doc(hidden)]
#[cfg(feature = "serial-log")]
pub fn _print(args: ::core::fmt::Arguments) {
    use core::fmt::Write;
    x86_64::instructions::interrupts::without_interrupts(|| {
        if !SERIAL_READY.load(Ordering::Relaxed) {
            return;
        }
        const BUF_LEN: usize = 256;
        let mut buf = [0u8; BUF_LEN];
        let mut pos = 0usize;
        struct W<'a> {
            buf: &'a mut [u8],
            pos: &'a mut usize,
        }
        impl Write for W<'_> {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                for &b in s.as_bytes() {
                    if *self.pos < self.buf.len() {
                        self.buf[*self.pos] = b;
                        *self.pos += 1;
                    }
                }
                Ok(())
            }
        }
        let mut w = W { buf: &mut buf, pos: &mut pos };
        let _ = w.write_fmt(args);

        let _guard = SERIAL_LOCK.lock();
        for b in &buf[..pos] {
            serial_write_byte(*b);
        }
    });
}

/// In khan cap (dung trong panic, ngat da tat). Chi xet het khi `SERIAL_READY`;
/// su dung `try_lock` de khong bao giu block neu `SERIAL_LOCK` dang du tri hoan
/// toan bo thoi gian cua boot.
pub fn emergency_print(args: core::fmt::Arguments<'_>) {
    use core::fmt::Write;
    x86_64::instructions::interrupts::without_interrupts(|| {
        if !SERIAL_READY.load(Ordering::Relaxed) {
            return;
        }
        const BUF_LEN: usize = 256;
        let mut buf = [0u8; BUF_LEN];
        let mut pos = 0usize;
        struct W<'a> {
            buf: &'a mut [u8],
            pos: &'a mut usize,
        }
        impl Write for W<'_> {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                for &b in s.as_bytes() {
                    if *self.pos < self.buf.len() {
                        self.buf[*self.pos] = b;
                        *self.pos += 1;
                    }
                }
                Ok(())
            }
        }
        let mut w = W { buf: &mut buf, pos: &mut pos };
        let _ = w.write_fmt(args);

        if let Some(_guard) = SERIAL_LOCK.try_lock() {
            for b in &buf[..pos] {
                serial_write_byte(*b);
            }
        }
    });
}