use super::*;

#[test]
fn rejects_failed_and_unpositioned_buffers() {
    let error = || FontSubsetError::BufferFailure {
        run_index: 2,
        start: 4,
        face_index: 3,
    };
    let mut buffer = Buffer::new();
    buffer.push(65, 4);
    assert!(check_buffer(&buffer, None, error).is_err());
    assert!(!buffer.reserve(usize::MAX)); // rejected before allocation by HarfRust's max_len
    for expected in [Some(1), None] {
        assert!(matches!(
            check_buffer(&buffer, expected, error),
            Err(FontSubsetError::BufferFailure {
                run_index: 2,
                start: 4,
                face_index: 3
            })
        ));
    }
}

#[test]
fn unicode_18_matches_harfrust_over_all_scalars() {
    // FNV-1a of one byte per scalar, in order, from HarfRust 0.16.2's private
    // ucd_gc(cp) in 10..=12. Surrogates are excluded. See check_font_marks.py.
    let mut fingerprint = 0xcbf29ce484222325u64;
    let mut emoji = 0xcbf29ce484222325u64;
    for ch in char::MIN..=char::MAX {
        emoji = (emoji ^ u64::from(marks::extended_pictographic(ch))).wrapping_mul(0x100000001b3);
        fingerprint = (fingerprint ^ u64::from(marks::is_mark(ch))).wrapping_mul(0x100000001b3);
    }
    assert_eq!(emoji, 0x6a1578bf243b76a5);
    assert_eq!(fingerprint, 0x29f52353d6173d77);
    for ch in ['\u{5c8}', '\u{5c9}', '\u{1ade}', '\u{10ecb}'] {
        assert!(marks::is_mark(ch));
    }
}
