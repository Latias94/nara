use nara_asset::image::{ImageColorSpace, ImageFormat};
use nara_ui::{
    UiColor, UiLayer, UiStyle,
    kernel::{
        UiAuthoringSnapshotBuilder, UiCompiler, UiCornerRadii, UiEnvironment, UiMeshVertex, UiNode,
        UiPoint, UiRoot, UiRootKey, UiSurfaceId, UiTheme, UiVisual,
    },
    text::bundled_font_face,
};

use super::*;

#[test]
fn mesh_keeps_its_unsnapped_vertices_own_clip_and_order_between_panels() {
    let panel = |color| {
        UiNode::new(UiStyle::absolute(0.0, 0.0, 64.0, 64.0)).with_visual(UiVisual::solid(color))
    };
    let mesh_color = UiColor::rgba(0.0, 1.0, 0.0, 0.5);
    let mesh = UiMesh::new(
        [[0.25, -2.0], [32.0, 4.0], [12.0, 28.0]]
            .map(|[x, y]| UiMeshVertex::new(UiPoint::new(x, y), mesh_color))
            .to_vec(),
        vec![0, 1, 2],
    )
    .unwrap();
    let root = UiRoot::new(
        UiRootKey::runtime("hud", "mesh-order").unwrap(),
        UiLayer::Base,
        UiStyle::fill(),
    )
    .with_child(panel(UiColor::rgba(1.0, 0.0, 0.0, 0.5)))
    .with_child(UiNode::new(UiStyle::absolute(12.25, 14.5, 16.0, 16.0)).with_mesh(mesh))
    .with_child(panel(UiColor::rgba(0.0, 0.0, 1.0, 0.5)));
    let snapshot = UiAuthoringSnapshotBuilder::new(1)
        .with_root(root)
        .build()
        .unwrap();
    let environment =
        UiEnvironment::new(UiSurfaceId::new(1).unwrap(), 64.0, 64.0, 1.25, 1, 1, 1, 1).unwrap();
    let frame = UiCompiler::new(bundled_font_face().unwrap(), Default::default())
        .unwrap()
        .compile(&snapshot, environment, UiTheme::default())
        .unwrap();
    let mut geometry = Geometry::default();
    geometry
        .prepare(
            &HudFrame::new(frame, []),
            Extent2d::new(80, 80).unwrap(),
            &mut GlyphAtlas::default(),
        )
        .unwrap();

    assert_eq!(geometry.draws.len(), 3);
    let [behind, mesh, ahead] = &geometry.draws[..] else {
        unreachable!()
    };
    assert_eq!(behind.indices, 0..6);
    assert_eq!(mesh.indices, 6..9);
    assert_eq!(ahead.indices, 9..15);
    assert_eq!(mesh.clip.0, [15, 18, 35, 38]);
    assert_eq!(&geometry.indices[6..9], &[4, 5, 6]);
    assert_eq!(geometry.vertices[4].color, mesh_color.components());
    let [x, y] = geometry.vertices[4].position;
    assert!(((x + 1.0) * 40.0 - 15.625).abs() < 0.001);
    assert!(((1.0 - y) * 40.0 - 15.625).abs() < 0.001);
}

#[test]
fn nine_slice_and_atlas_region_share_one_image_batch() {
    let image_id = UiImageId::new("test://hud/atlas").unwrap();
    let image = ImageAsset::new(
        ImageExtent::new(8, 8),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 8 * 8 * 4],
    )
    .unwrap();
    let texture = Texture::Image(image.content_hash());
    let tint = UiColor::rgba(0.2, 0.4, 1.0, 0.75);
    let region = UiImageRegion::new(0.25, 0.25, 0.75, 0.75).unwrap();
    let visual = UiVisual::image(image_id.clone(), tint).with_image_region(region);
    let sliced = visual
        .clone()
        .with_nine_slice(UiNineSlice::new(1.0, 1.0, 1.0, 1.0).unwrap())
        .with_radii(UiCornerRadii::all(2.0).unwrap());
    let root = UiRoot::new(
        UiRootKey::runtime("hud", "nine-slice-batch").unwrap(),
        UiLayer::Base,
        UiStyle::fill(),
    )
    .with_children([
        UiNode::new(UiStyle::absolute(2.0, 3.0, 20.0, 16.0)).with_visual(sliced),
        UiNode::new(UiStyle::absolute(24.0, 3.0, 12.0, 16.0)).with_visual(visual),
    ]);
    let snapshot = UiAuthoringSnapshotBuilder::new(1)
        .with_root(root)
        .build()
        .unwrap();
    let environment =
        UiEnvironment::new(UiSurfaceId::new(1).unwrap(), 40.0, 24.0, 1.5, 1, 1, 1, 1).unwrap();
    let frame = UiCompiler::new(bundled_font_face().unwrap(), Default::default())
        .unwrap()
        .compile(&snapshot, environment, UiTheme::default())
        .unwrap();
    assert_eq!(frame.paint().len(), 2);

    let mut geometry = Geometry::default();
    geometry
        .prepare(
            &HudFrame::new(frame, [(image_id, image)]),
            Extent2d::new(60, 36).unwrap(),
            &mut GlyphAtlas::default(),
        )
        .unwrap();
    assert_eq!(geometry.vertices.len(), 4 * 10);
    assert_eq!(geometry.draws.len(), 1);
    assert_eq!(geometry.draws[0].texture, texture);
    assert_eq!(geometry.draws[0].indices, 0..60);
    assert_eq!(geometry.images.len(), 1);
    assert!(geometry.vertices.iter().all(|vertex| {
        vertex.mode == 0 && vertex.radii == [0.0; 4] && vertex.color == tint.components()
    }));
    assert_eq!(geometry.vertices[0].uv, [0.25, 0.25]);
    assert_eq!(geometry.vertices[2].uv, [0.375, 0.375]);
    assert_eq!(geometry.vertices[16].uv, [0.375, 0.375]);
    assert_eq!(geometry.vertices[18].uv, [0.625, 0.625]);
    assert_eq!(geometry.vertices[34].uv, [0.75, 0.75]);
    assert_eq!(geometry.vertices[36].uv, [0.25, 0.25]);
    assert_eq!(geometry.vertices[38].uv, [0.75, 0.75]);
    let [x, y] = geometry.vertices[2].position;
    assert!(((x + 1.0) * 30.0 - 5.0).abs() < 0.001);
    assert!(((1.0 - y) * 18.0 - 7.0).abs() < 0.001);
}
