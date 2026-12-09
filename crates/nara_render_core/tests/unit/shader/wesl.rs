
use super::*;

#[test]
fn library_fingerprint_is_independent_of_checkout_line_endings() {
    let path = "nara::core::math";
    let lf = "// Café\nconst PI: f32 = 3.14;\n";
    let crlf = "// Café\r\nconst PI: f32 = 3.14;\r\n";
    let mixed = "// Café\r\nconst PI: f32 = 3.14;\n";
    let fingerprint = library_fingerprint(&[(path, lf)]);
    assert_eq!(fingerprint, library_fingerprint(&[(path, crlf)]));
    assert_eq!(fingerprint, library_fingerprint(&[(path, mixed)]));
    assert_ne!(fingerprint, library_fingerprint(&[(path, lf.trim_end())]));
    assert_ne!(
        fingerprint,
        library_fingerprint(&[("nara::other::math", lf)])
    );
}
