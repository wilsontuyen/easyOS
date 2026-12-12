use uart_16550::SerialPort;
use spin::Mutex;

pub static SERIAL1: Mutex<SerialPort> = Mutex::new(unsafe { SerialPort::new(0x3F8) });

pub fn init() {
    SERIAL1.lock().init();
}

pub fn emergency_print(args: core::fmt::Arguments<'_>) {
    use core::fmt::Write;
    x86_64::instructions::interrupts::without_interrupts(|| {
        if let Some(mut port) = SERIAL1.try_lock() { let _ = port.write_fmt(args); }
    });
}

#[macro_export]
macro_rules! emergency_println {
    ($fmt:expr $(, $arg:expr)* $(,)?) => {
        $crate::serial::emergency_print(format_args!(concat!($fmt, "\n") $(, $arg)*))
    };
}

#[doc(hidden)]
pub fn _print(args: ::core::fmt::Arguments) {
    use core::fmt::Write;
    x86_64::instructions::interrupts::without_interrupts(|| {
        SERIAL1
            .lock()
            .write_fmt(args)
            .expect("Ghi ra cổng Serial thất bại");
    });
}

#[macro_export]
macro_rules! serial_print {
    ($($arg:tt)*) => {
        $crate::serial::_print(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! serial_println {
    () => ($crate::serial_print!("\n"));
    ($fmt:expr) => ($crate::serial_print!(concat!($fmt, "\n")));
    ($fmt:expr, $($arg:tt)*) => ($crate::serial_print!(
        concat!($fmt, "\n"), $($arg)*));
}
