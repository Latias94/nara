//! Canonical line endings for embedded and packaged Fret sources.
use std::borrow::Cow;

pub(super) fn normalize(source: &str) -> Cow<'_, str> {
    if source.contains("\r\n") {
        Cow::Owned(source.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(source)
    }
}

#[cfg(any(test, all(feature = "fret-authoring", any(unix, windows))))]
pub(super) fn document_bytes(bytes: &[u8]) -> std::sync::Arc<[u8]> {
    // Leave decoding errors intact for the compiler and its source spans.
    if bytes.contains(&b'\r')
        && let Ok(text) = std::str::from_utf8(bytes)
    {
        return normalize(text).as_bytes().into();
    }
    bytes.into()
}

#[test]
fn embedded_and_packaged_sources_agree_on_mixed_line_endings() {
    let source = "café\r\n世界\nend\r";
    let expected = "café\n世界\nend\r";
    assert_eq!(normalize(source), expected);
    assert_eq!(&*document_bytes(source.as_bytes()), expected.as_bytes());
    assert!(matches!(normalize(expected), Cow::Borrowed(_)));
}

#[test]
fn malformed_utf8_preserves_bytes_even_around_crlf() {
    for bytes in [&b"\xff\r\nb"[..], &b"a\r\n\xe2\x82"[..]] {
        assert_eq!(&*document_bytes(bytes), bytes);
    }
}
