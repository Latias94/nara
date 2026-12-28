#![cfg(feature = "runtime")]
use nara_asset::{
    RenderImage2d,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_ui::UiDocument;

#[test]
fn switching_named_texture_source_clears_previous_binding() {
    let mut doc =
        UiDocument::from_fretb(include_bytes!("fixtures/warm_sprite.fretb"), "Hud").unwrap();
    let handle = RenderImage2d::allocate_handle().unwrap();
    let name = "color.png";
    doc.set_frame_image(name, handle);
    doc.set_frame_image(name, handle);
    assert_eq!(doc.frame_image(name), Some(handle));
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap();
    doc.set_image(name, image);
    assert_eq!(doc.frame_image(name), None);
    doc.set_texture_source(name, handle);
    assert_eq!(doc.frame_image(name), Some(handle));
}
