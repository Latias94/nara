use super::*;

#[test]
fn pinned_winit_codes_roundtrip_through_the_physical_map() {
    assert_eq!(MAPPED_WINIT_CODES.len(), 194);
    for &native in MAPPED_WINIT_CODES {
        let key = convert_physical_key(PhysicalKey::Code(native))
            .expect("every pinned Winit code has a Nara physical key");
        assert_eq!(winit_key_code(key), Some(native), "{key:?}");
    }
}
