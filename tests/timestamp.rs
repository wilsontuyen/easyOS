#[path = "../kernel/src/timestamp.rs"]
mod timestamp;

#[test]
fn calendar_fat_roundtrips_and_unknown_dates() {
    for (y, m, d) in [
        (1980, 1, 1),
        (2000, 2, 29),
        (2026, 12, 7),
        (2100, 3, 1),
        (2107, 12, 31),
    ] {
        let ts = timestamp::from_calendar(y, m, d, 23, 59, 58);
        assert_eq!(timestamp::calendar(ts), (y, m, d, 23, 59, 58));
        let (date, time) = timestamp::to_fat(ts);
        assert_eq!(timestamp::from_fat(date, time), ts);
    }
    assert_eq!(timestamp::from_fat(0, 0), 0);
    assert_eq!(timestamp::from_calendar(2100, 2, 29, 0, 0, 0), 0);
    assert_eq!(timestamp::from_calendar(2026, 4, 31, 0, 0, 0), 0);
    assert_eq!(timestamp::to_fat(0), (0, 0));
}
