use super::*;

#[test]
fn projected_bin_borrows_only_the_addressed_prefix_after_validating_the_original_length() {
    let json = br#"{
        "buffers":[{"byteLength":256},{"uri":"companion.bin","byteLength":1024}],
        "bufferViews":[
            {"buffer":0,"byteOffset":8,"byteLength":24},
            {"buffer":0,"byteLength":4},
            {"buffer":1,"byteLength":1024}
        ]
    }"#;
    let root = Json::document(json);
    let bin = [0; 256];
    let mut edits = JsonEdits::new(json);
    assert!(project_bin(root, &bin[..32], &mut edits).is_err());
    let (uri, data) = project_bin(root, &bin, &mut edits).unwrap().unwrap();
    assert!(std::ptr::eq(data, &bin[..32]));
    let projected = edits.finish().unwrap();
    let buffer = Json::document(&projected)
        .member(b"buffers")
        .unwrap()
        .elements()
        .next()
        .unwrap();
    assert_eq!(buffer.member(b"byteLength").unwrap().index(), Some(32));
    assert!(buffer.member(b"uri").unwrap().is_string(uri.as_bytes()));
}

#[test]
fn projected_image_cannot_read_glb_padding() {
    let json = br#"{
        "buffers":[{"byteLength":5}],
        "bufferViews":[{"buffer":0,"byteOffset":4,"byteLength":4}],
        "images":[{"mimeType":"image/ktx2","bufferView":0}]
    }"#;
    let mut images = BTreeMap::new();
    let mut edits = JsonEdits::new(json);
    let error =
        project_images(Json::document(json), Some(&[0; 8]), &mut edits, &mut images).unwrap_err();
    assert!(error.to_string().contains("truncated KTX2 buffer view"));
    assert!(images.is_empty());
}
