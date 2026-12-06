//! Minimal CMOS MC146818 Real-Time Clock reader (ports 0x70 / 0x71).
use x86_64::instructions::port::Port;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl DateTime {
    pub const fn empty() -> Self {
        Self {
            year: 2026,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
        }
    }
}

#[inline]
fn read_cmos(reg: u8) -> u8 {
    unsafe {
        Port::<u8>::new(0x70).write(reg & 0x7f);
        Port::<u8>::new(0x71).read()
    }
}

#[inline]
fn bcd_to_bin(val: u8) -> u8 {
    (val & 0x0f) + ((val >> 4) * 10)
}

/// Cheap change detector; returns `u8::MAX` if RTC update is in progress so the
/// GUI loop never spins waiting for CMOS UIP with interrupts disabled.
pub fn second_marker() -> u8 {
    x86_64::instructions::interrupts::without_interrupts(|| {
        if read_cmos(0x0a) & 0x80 != 0 {
            u8::MAX
        } else {
            read_cmos(0x00)
        }
    })
}

fn sample_raw() -> (u8, u8, u8, u8, u8, u8, u8, u8) {
    for _ in 0..10_000 {
        if read_cmos(0x0a) & 0x80 == 0 {
            break;
        }
        core::hint::spin_loop();
    }
    (
        read_cmos(0x00),
        read_cmos(0x02),
        read_cmos(0x04),
        read_cmos(0x07),
        read_cmos(0x08),
        read_cmos(0x09),
        read_cmos(0x32),
        read_cmos(0x0b),
    )
}

pub fn now() -> DateTime {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut first = sample_raw();
        for _ in 0..3 {
            let second = sample_raw();
            if first == second {
                break;
            }
            first = second;
        }
        let (mut sec, mut min, mut hour, mut day, mut month, mut year, mut century, status_b) =
            first;
        let is_pm = (status_b & 0x02 == 0) && (hour & 0x80 != 0);
        hour &= 0x7f;

        if status_b & 0x04 == 0 {
            sec = bcd_to_bin(sec);
            min = bcd_to_bin(min);
            hour = bcd_to_bin(hour);
            day = bcd_to_bin(day);
            month = bcd_to_bin(month);
            year = bcd_to_bin(year);
            century = bcd_to_bin(century);
        }

        if status_b & 0x02 == 0 {
            hour = if is_pm { (hour % 12) + 12 } else { hour % 12 };
        }

        let full_year = if (19..=29).contains(&century) {
            century as u16 * 100 + year as u16
        } else {
            2000 + year as u16
        };

        DateTime {
            year: full_year,
            month: month.clamp(1, 12),
            day: day.clamp(1, 31),
            hour: hour.min(23),
            minute: min.min(59),
            second: sec.min(59),
        }
    })
}
