use nara_ui::text::{
    BUNDLED_FONT_BYTE_LEN, BUNDLED_FONT_LICENSE_SHA256, BUNDLED_FONT_SHA256, FontFace,
    FontFaceError, MAX_FONT_CONTAINER_BYTES, bundled_font_face,
};
use sha2::{Digest, Sha256};

const BUNDLED_BYTES: &[u8] = include_bytes!("../../assets/FiraSans-Bold.ttf");
const LICENSE_BYTES: &[u8] = include_bytes!("../../assets/FiraSans-LICENSE.txt");

#[test]
fn bundled_face_has_exact_provenance_and_metadata() {
    assert_eq!(BUNDLED_BYTES.len(), BUNDLED_FONT_BYTE_LEN);
    assert_eq!(sha256(BUNDLED_BYTES), BUNDLED_FONT_SHA256);
    assert_eq!(sha256(LICENSE_BYTES), BUNDLED_FONT_LICENSE_SHA256);

    let face = bundled_font_face().expect("the bundled face should remain admissible");
    assert_eq!(face.byte_len(), 438_028);
    assert_eq!(face.face_index(), 0);
    assert_eq!(face.family_name(), "Fira Sans");
    assert!(!face.id().as_bytes().iter().all(|byte| *byte == 0));
}

#[test]
fn malformed_containers_and_out_of_bounds_face_indices_fail_before_publication() {
    assert_eq!(
        FontFace::from_bytes(Vec::new(), 0),
        Err(FontFaceError::Empty)
    );
    assert!(matches!(
        FontFace::from_bytes(vec![0; 32], 0),
        Err(FontFaceError::Malformed)
    ));
    assert!(matches!(
        FontFace::from_bytes(BUNDLED_BYTES[..64].to_vec(), 0),
        Err(FontFaceError::Malformed)
    ));
    assert!(matches!(
        FontFace::from_bytes(BUNDLED_BYTES.to_vec(), 1),
        Err(FontFaceError::FaceIndexOutOfBounds {
            requested: 1,
            faces: 1,
        })
    ));

    let mut collection = b"ttcf\0\x01\0\0\0\0\0\x02".to_vec();
    collection.extend_from_slice(&20_u32.to_be_bytes());
    collection.extend_from_slice(&20_u32.to_be_bytes());
    assert!(matches!(
        FontFace::from_bytes(collection, 0),
        Err(FontFaceError::Malformed)
    ));
}

#[test]
fn a_face_without_a_character_map_is_rejected_before_publication() {
    let mut bytes = BUNDLED_BYTES.to_vec();
    let tables = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    let cmap = bytes[12..][..tables * 16]
        .chunks_exact_mut(16)
        .find(|record| &record[..4] == b"cmap")
        .unwrap();
    cmap[12..16].copy_from_slice(&0_u32.to_be_bytes());
    assert_eq!(
        FontFace::validate_bytes(&bytes, 0),
        Err(FontFaceError::Malformed)
    );
}

#[test]
fn character_map_requires_a_unicode_platform_and_encoding() {
    let format6: Vec<_> = [6_u16, 12, 0, u16::from(b'A'), 1, 1]
        .into_iter()
        .flat_map(u16::to_be_bytes)
        .collect();
    for (platform, encoding) in [(0, 5), (0, 7), (1, 0), (3, 0), (3, 2), (3, 10)] {
        let bytes = font_with_cmap(platform, encoding, &format6);
        assert_eq!(
            FontFace::validate_bytes(&bytes, 0),
            Err(FontFaceError::Malformed)
        );
    }
    for (platform, encoding) in [(0, 3), (3, 1)] {
        let bytes = font_with_cmap(platform, encoding, &format6);
        assert_eq!(FontFace::validate_bytes(&bytes, 0), Ok(()));
    }
}

#[test]
fn oversized_font_is_rejected_before_parser_work() {
    let oversized = vec![0; MAX_FONT_CONTAINER_BYTES + 1];
    assert_eq!(
        FontFace::from_bytes(oversized, 0),
        Err(FontFaceError::ContainerTooLarge {
            actual: MAX_FONT_CONTAINER_BYTES + 1,
            maximum: MAX_FONT_CONTAINER_BYTES,
        })
    );
}

fn font_with_cmap(platform: u16, encoding: u16, subtable: &[u8]) -> Vec<u8> {
    let mut bytes = BUNDLED_BYTES.to_vec();
    let table_count = usize::from(u16::from_be_bytes(bytes[4..6].try_into().unwrap()));
    let record = bytes[12..12 + table_count * 16]
        .chunks_exact_mut(16)
        .find(|record| &record[..4] == b"cmap")
        .unwrap();
    let offset = u32::from_be_bytes(record[8..12].try_into().unwrap()) as usize;
    let length = 12 + subtable.len();
    record[12..16].copy_from_slice(&(length as u32).to_be_bytes());
    let cmap = &mut bytes[offset..offset + length];
    cmap[..4].copy_from_slice(&[0, 0, 0, 1]);
    cmap[4..6].copy_from_slice(&platform.to_be_bytes());
    cmap[6..8].copy_from_slice(&encoding.to_be_bytes());
    cmap[8..12].copy_from_slice(&12_u32.to_be_bytes());
    cmap[12..].copy_from_slice(subtable);
    bytes
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
