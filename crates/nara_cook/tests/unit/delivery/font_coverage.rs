use super::*;
use nara_asset_formats::font::{FontContainer, FontFaceError, FontInstance};

const CJK: &[u8] = include_bytes!("../../fixtures/NotoSansSC-Callsign.otf");

#[test]
fn coverage_is_unique_sorted_and_uses_fallback_faces() {
    let latin = FontFace::from_bytes(
        std::fs::read("../nara_ui/assets/FiraSans-Regular.ttf").unwrap(),
        0,
    )
    .unwrap();
    let cjk = FontFace::from_slice(CJK, 0).unwrap();
    let corpus = "航\nA\t航A\u{200d}\u{2067}\u{fe0f}\u{10ffff}\u{10fffe} ";
    let first = DeliveryImporters::audit_font_corpus_coverage(std::slice::from_ref(&latin), corpus);
    assert_eq!(first.covered, 1);
    assert_eq!(first.missing, ['航', '\u{10fffe}', '\u{10ffff}']);
    let all = DeliveryImporters::audit_font_corpus_coverage(&[latin, cjk], corpus);
    assert_eq!((all.total_unique, all.covered), (4, 2));
    assert_eq!(all.missing, ['\u{10fffe}', '\u{10ffff}']);
    assert_eq!(
        DeliveryImporters::audit_font_corpus_coverage(&[], "BAA").missing,
        ['A', 'B']
    );
}

#[test]
fn visible_format_signs_need_glyphs_but_default_ignorables_do_not() {
    let report =
        DeliveryImporters::audit_font_corpus_coverage(&[], "\u{0600}\u{034f}\u{2065}\u{e0fff}");
    assert_eq!(report.total_unique, 1);
    assert_eq!(report.missing, ['\u{0600}']);
}

// Two independent directory entries can share the same SFNT data.
fn collection() -> Vec<u8> {
    let mut bytes = b"ttcf\0\x01\0\0\0\0\0\x02\0\0\0\x14\0\0\0\x14".to_vec();
    bytes.extend_from_slice(CJK);
    let count = u16::from_be_bytes([CJK[4], CJK[5]]);
    for record in bytes[32..]
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .take(count as usize)
    {
        let offset = u32::from_be_bytes(record[8..12].try_into().unwrap());
        record[8..12].copy_from_slice(&(offset + 20).to_be_bytes());
    }
    bytes
}

#[test]
fn all_directories_are_checked_before_cache_admission() {
    use nara_asset::{AssetProductRef, NpakEntryKind};
    let id = AssetProductRef::primary("0193a100-1111-7000-8000-000000000701".parse().unwrap());
    let mut bytes = collection();
    let decode = |bytes: &[u8]| {
        crate::delivery::product_validation::decode(id, NpakEntryKind::Font, bytes, &[]).is_ok()
    };
    let meta = nara_asset::AssetMeta::from_ron(format!(
        r#"(id:"{}", importer:"{}", settings:())"#,
        id.source_id(),
        nara_asset::FONT_IMPORTER
    ))
    .unwrap();
    let ctx = nara_asset::ImportContext::new(&meta, "desktop");
    let registry = crate::delivery::default_importers().unwrap();
    assert!(registry.import(&bytes, &ctx).is_ok());
    assert!(decode(&bytes));
    bytes[16..20].fill(0xff);
    assert!(FontFace::validate_bytes(&bytes, 0).is_ok());
    assert_eq!(
        FontContainer::validate_bytes(&bytes),
        Err(FontFaceError::Malformed)
    );
    assert!(FontContainer::from_bytes(bytes.clone()).is_err());
    assert!(registry.import(&bytes, &ctx).is_err());
    assert!(!decode(&bytes));
}

#[test]
fn collection_and_instance_identities_are_canonical() {
    use std::sync::Arc;
    let bytes = Arc::new(collection());
    let file = FontContainer::from_shared_bytes(bytes.clone()).unwrap();
    assert_eq!(file.id().as_bytes(), blake3::hash(&bytes).as_bytes());
    assert_eq!(file.face_count(), 2);
    assert!(matches!(
        file.face(2),
        Err(FontFaceError::FaceIndexOutOfBounds { faces: 2, .. })
    ));
    for face in file.faces() {
        assert!(Arc::ptr_eq(&bytes, &face.shared_bytes()));
        assert_eq!(
            face.id(),
            FontFace::from_shared_bytes(bytes.clone(), face.face_index())
                .unwrap()
                .id()
        );
    }
    let instance = |index, coords| FontInstance::new(file.face(index).unwrap(), coords);
    let coords = [(*b"wght", 400.), (*b"slnt", -0.)];
    let a = instance(0, coords).unwrap();
    assert_eq!(a.variation_coords()[0], (*b"slnt", 0.));
    assert_eq!(
        a.id(),
        instance(0, [(*b"slnt", 0.), coords[0]]).unwrap().id()
    );
    assert_ne!(a.id(), instance(1, coords).unwrap().id());
    assert_ne!(
        a.id(),
        instance(0, [(*b"wght", 500.), coords[1]]).unwrap().id()
    );
    assert!(instance(0, [coords[0]; 2]).is_err());
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(instance(0, [coords[0], (*b"slnt", value)]).is_err());
    }
}

#[test]
fn second_collection_face_cooks_to_standalone_sfnt_without_losing_source_identity() {
    use crate::font_subset::{FontRunSpec, cook_font_subsets};
    let face = FontFace::from_bytes(collection(), 1).unwrap();
    let spec = FontRunSpec {
        text: "航".into(),
        ..Default::default()
    };
    let cook = cook_font_subsets(std::slice::from_ref(&face), &[spec], Default::default()).unwrap();
    let artifact = cook.artifacts.into_values().next().unwrap();
    assert_eq!(artifact.source_face_id, face.id());
    assert_eq!(
        artifact.instance_id,
        FontInstance::new(face, []).unwrap().id()
    );
    let output = FontContainer::from_bytes(artifact.subset_bytes.to_vec()).unwrap();
    assert_eq!(output.face_count(), 1);
    assert!(output.face(0).unwrap().charmap().map('航').is_some());
}
