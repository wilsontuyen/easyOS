//! Filesystem timestamps: seconds since 1970, with 0 reserved for unknown dates.
pub fn leap(year: u16) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

pub fn from_calendar(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> u64 {
    if !(1970..=2107).contains(&year)
        || !(1..=12).contains(&month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return 0;
    }
    let months = [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day == 0 || day > months[month as usize - 1] {
        return 0;
    }
    let mut days = 0u64;
    for y in 1970..year {
        days += if leap(y) { 366 } else { 365 };
    }
    for m in 0..month as usize - 1 {
        days += months[m] as u64;
    }
    (days + day as u64 - 1) * 86400 + hour as u64 * 3600 + minute as u64 * 60 + second as u64
}

pub fn calendar(seconds: u64) -> (u16, u8, u8, u8, u8, u8) {
    let mut days = seconds / 86400;
    let mut year = 1970;
    while year < 2108 {
        let count = if leap(year) { 366 } else { 365 };
        if days < count {
            break;
        }
        days -= count;
        year += 1;
    }
    let months = [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 0;
    while month < 11 && days >= months[month] {
        days -= months[month];
        month += 1;
    }
    (
        year,
        month as u8 + 1,
        days as u8 + 1,
        (seconds / 3600 % 24) as u8,
        (seconds / 60 % 60) as u8,
        (seconds % 60) as u8,
    )
}

pub fn from_fat(date: u16, time: u16) -> u64 {
    from_calendar(
        1980 + (date >> 9),
        ((date >> 5) & 15) as u8,
        (date & 31) as u8,
        (time >> 11) as u8,
        ((time >> 5) & 63) as u8,
        ((time & 31) * 2) as u8,
    )
}

pub fn to_fat(seconds: u64) -> (u16, u16) {
    if seconds == 0 {
        return (0, 0);
    }
    let (year, month, day, hour, minute, second) = calendar(seconds);
    if !(1980..=2107).contains(&year) {
        return (0, 0);
    }
    (
        ((year - 1980) << 9) | (month as u16) << 5 | day as u16,
        (hour as u16) << 11 | (minute as u16) << 5 | second as u16 / 2,
    )
}

pub fn now() -> u64 {
    #[cfg(target_os = "none")]
    {
        let t = crate::rtc::now();
        from_calendar(t.year, t.month, t.day, t.hour, t.minute, t.second)
    }
    #[cfg(all(not(target_os = "none"), test))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
    #[cfg(all(not(target_os = "none"), not(test)))]
    {
        // Chỉ dùng khi build/check trên host (không phải target kernel none).
        0
    }
}
