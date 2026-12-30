#![cfg(feature = "font")]

use nara_asset_formats::font::{FontContainer, FontFaceError, MAX_FONT_CONTAINER_BYTES};

#[test]
fn invalid_containers_fail_before_face_selection() {
    assert_eq!(
        FontContainer::validate_bytes(&[]),
        Err(FontFaceError::Empty)
    );
    assert!(matches!(
        FontContainer::from_bytes(vec![0; MAX_FONT_CONTAINER_BYTES + 1]),
        Err(FontFaceError::ContainerTooLarge { .. })
    ));
    for bytes in [
        b"ttcf".as_slice(),
        b"ttcf\0\x01\0\0\0\0\0\0",
        b"ttcf\0\x01\0\0\0\0\0\x02\0\0\0\x14",
        b"ttcf\0\x01\0\0\xff\xff\xff\xff",
        b"OTTO\0\x01\0\0",
    ] {
        assert_eq!(
            FontContainer::validate_bytes(bytes),
            Err(FontFaceError::Malformed)
        );
        assert!(matches!(
            FontContainer::from_bytes(bytes.to_vec()),
            Err(FontFaceError::Malformed)
        ));
    }
}
