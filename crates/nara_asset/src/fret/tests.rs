use crate::image::ImageExtent;

use super::*;

fn path(path: &str) -> AssetSourcePath {
    AssetSourcePath::new(path).unwrap()
}

fn product(id: &str) -> AssetProductRef {
    AssetProductRef::primary(id.parse().unwrap())
}

#[test]
fn cooked_document_bundle_preserves_uris_bytes_and_typed_resources() {
    let font = path("@fret_ui/app/fonts/inter.ttf");
    let atlas = path("ui/status.atlas.json");
    let link = FretAssetLink {
        product: product("0193a100-1111-7000-8000-000000000003"),
        kind: NpakEntryKind::FretAtlas,
    };
    let fretb = b"FRETB\0\x01\0test binary image";
    let bundle = FretDocumentAsset::new(
        Arc::from(fretb.as_slice()),
        FretHostBindings {
            externs: vec!["ui.label".into()],
            actions: vec!["ui.click".into()],
            record_fields: BTreeMap::from([(14, vec!["label".into(), "key".into()])]),
        },
        BTreeMap::from([(font.clone(), Arc::from(b"embedded font".as_slice()))]),
        BTreeMap::from([(atlas, link)]),
    )
    .unwrap()
    .with_internal_row_entries(vec!["DetailRow".into()])
    .unwrap();
    let bytes = bundle.encode_cooked().unwrap();
    assert_eq!(bytes.len(), bundle.encoded_len());
    assert_eq!(&bytes[..6], b"NUID\x02\x00");
    let decoded = FretDocumentAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded, bundle);
    assert_eq!(decoded.fretb(), fretb);
    assert_eq!(
        decoded.embedded().next(),
        Some((&font, b"embedded font".as_slice()))
    );
    assert_eq!(decoded.resource("ui/status.atlas.json"), Some(link));
    assert_eq!(decoded.internal_row_entries(), ["DetailRow"]);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    for end in 0..bytes.len() {
        assert!(FretDocumentAsset::from_cooked(&bytes[..end]).is_err());
    }
    let mut v1 = bytes[..bytes.len() - 4 - "DetailRow".len()].to_vec();
    v1[4] = 1;
    let legacy = FretDocumentAsset::from_cooked(&v1).unwrap();
    assert!(legacy.internal_row_entries().is_empty());
    assert_eq!(legacy.fretb(), fretb);
    assert_eq!(legacy.bindings(), bundle.bindings());
}

#[test]
fn cooked_atlas_has_validated_page_and_slice_geometry() {
    let image = product("0193a100-1111-7000-8000-000000000004");
    let pages = vec![FretAtlasPage {
        image,
        size: ImageExtent::new(32, 24),
    }];
    let sliced = FretAtlasSprite {
        page: 0,
        uv: [0.0, 0.0, 0.5, 1.0],
        nine_slice: Some([2.0, 2.0, 4.0, 3.0]),
    };
    let atlas =
        FretAtlasAsset::new(pages.clone(), BTreeMap::from([("panel".into(), sliced)])).unwrap();
    let mut bytes = atlas.encode_cooked().unwrap();
    assert_eq!(&bytes[..6], b"NUIA\x01\x00");
    let decoded = FretAtlasAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded, atlas);
    assert_eq!(decoded.sprite("panel"), Some(sliced));
    assert_eq!(
        decoded.dependencies().collect::<Vec<_>>(),
        [(image, NpakEntryKind::Image)]
    );
    bytes[4] = 2;
    assert!(matches!(
        FretAtlasAsset::from_cooked(&bytes),
        Err(FretAssetError::UnsupportedVersion(2))
    ));
    for bad in [
        FretAtlasSprite { page: 1, ..sliced },
        FretAtlasSprite {
            uv: [f32::NAN, 0.0, 0.5, 1.0],
            ..sliced
        },
        FretAtlasSprite {
            nine_slice: Some([-1.0, 0.0, 0.0, 0.0]),
            ..sliced
        },
        FretAtlasSprite {
            nine_slice: Some([8.0, 8.0, 4.0, 3.0]),
            ..sliced
        },
        FretAtlasSprite {
            nine_slice: Some([2.0, 2.0, 12.0, 13.0]),
            ..sliced
        },
    ] {
        assert!(FretAtlasAsset::new(pages.clone(), BTreeMap::from([("bad".into(), bad)])).is_err());
    }
}
