#![allow(dead_code)]
#[path = "../kernel/src/text.rs"]
mod text;
#[path = "../kernel/src/text_navigation.rs"]
mod text_navigation;

#[test]
fn complete_vietnamese_alphabet_has_distinct_nonempty_glyphs() {
    let vowels = "àáảãạăằắẳẵặâầấẩẫậèéẻẽẹêềếểễệìíỉĩịòóỏõọôồốổỗộơờớởỡợùúủũụưừứửữựỳýỷỹỵđ";
    for c in vowels
        .chars()
        .chain(vowels.chars().flat_map(char::to_uppercase))
    {
        let glyph = text::font_glyph(c).unwrap_or_else(|| panic!("Missing {c}"));
        assert!(glyph.iter().any(|&v| v > 0), "Blank {c}");
    }
    assert_ne!(text::font_glyph('ụ'), text::font_glyph('ú'));
    assert_ne!(text::font_glyph('ợ'), text::font_glyph('ớ'));
}

#[test]
fn latin_and_vietnamese_share_baseline_and_antialiasing() {
    assert_eq!(text::FONT_WIDTH * text::FONT_HEIGHT, 112);
    assert_eq!(text::FONT_BASELINE, 12);
    for (plain, accented) in [('a', 'á'), ('e', 'è'), ('o', 'ó'), ('u', 'ù'), ('A', 'Á')] {
        let a = text::font_glyph(plain).unwrap();
        let b = text::font_glyph(accented).unwrap();
        // The lower bodies must occupy exactly the same pixels, not jump a row.
        assert_eq!(&a[8 * 7..11 * 7], &b[8 * 7..11 * 7], "{plain}/{accented}");
        assert!(a.iter().any(|&alpha| alpha > 0 && alpha < 255));
        assert!(b.iter().any(|&alpha| alpha > 0 && alpha < 255));
    }
}
#[test]
fn composed_and_decomposed_vietnamese_have_identical_screen_cells() {
    let nfc = "Phụ trợ Hệ thống Thư mục Đặng Ắ Ậ";
    let nfd = "Phu\u{323} tro\u{31b}\u{323} He\u{323}\u{302} tho\u{302}\u{301}ng Thu\u{31b} mu\u{323}c Đa\u{306}\u{323}ng A\u{306}\u{301} A\u{323}\u{302}";
    assert_eq!(
        text::cells(nfc).collect::<String>(),
        text::cells(nfd).collect::<String>()
    );
    assert_eq!(text::cell_end("ụ\u{301}", 1), "ụ".len());
    assert_eq!(text::cell_end("u\u{323}x", 1), "u\u{323}".len());
}
#[test]
fn clipped_buffers_and_cursor_boundaries_remain_utf8_without_bom() {
    let value = "Phụ trợ / Thư mục 😀";
    for limit in 0..=value.len() + 1 {
        let mut out = vec![0; limit];
        let n = text::copy(value, &mut out);
        assert!(std::str::from_utf8(&out[..n]).is_ok());
        assert!(value.starts_with(std::str::from_utf8(&out[..n]).unwrap()));
    }
    assert_eq!(text::without_bom("\u{feff}Tiếng Việt"), "Tiếng Việt");
    let value = "ụợ😀".as_bytes();
    assert_eq!(text::next(value, 0), 3);
    assert_eq!(text::previous(value, 6), 3);
    assert_eq!(text::previous(value, value.len()), 6);
    for (i, _) in "Thư mục\nPhụ trợ".char_indices() {
        let value = "Thư mục\nPhụ trợ".as_bytes();
        let (row, col) = text_navigation::position(value, 4, i);
        assert_eq!(text_navigation::index_at(value, 4, row, col), i);
    }
}

#[test]
fn kernel_sources_are_utf8_without_bom() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("kernel/src");
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes.starts_with(&[0xef, 0xbb, 0xbf]),
                "BOM in {}",
                path.display()
            );
            assert!(
                std::str::from_utf8(&bytes).is_ok(),
                "Not UTF-8: {}",
                path.display()
            );
            let source = std::str::from_utf8(&bytes).unwrap();
            for marker in ["áº", "á»", "Ã¡", "Æ°", "Ä‘", "\u{fffd}"] {
                assert!(!source.contains(marker), "Mojibake {marker:?} in {}", path.display());
            }
        }
    }
}
