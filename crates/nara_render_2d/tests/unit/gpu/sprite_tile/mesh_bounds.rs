use super::*;

#[test]
fn skinned_bounds_include_f32_cancellation_before_projection() {
    use crate::mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dVertex, SkinWeight2d};
    use nara_render_core::ViewportRect;
    let viewport = ViewportRect::new(0, 0, 128, 128).unwrap();
    let mapping = ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap();
    let x = 100_000_000.0_f32;
    let scale = 1.0 + f32::EPSILON;
    let translation = -(x + 8.0);
    // Separate f32 multiply/add places the left edge on screen. Exact arithmetic
    // puts the entire triangle to the right of the viewport.
    assert_eq!(x * scale + translation, 0.0);
    assert!(f64::from(x) * f64::from(scale) + f64::from(translation) > 2.0);
    let vertices = [
        Vec2::new(x, -1.0),
        Vec2::new(x + 8.0, 0.0),
        Vec2::new(x, 1.0),
    ]
    .map(|position| Mesh2dVertex {
        position,
        uv: Vec2::ZERO,
        color: [1.0; 4],
    });
    let geometry = Mesh2dAsset::new_skinned(
        vertices.to_vec(),
        vec![0, 1, 2],
        vec![SkinWeight2d::rigid(0); 3],
    )
    .unwrap();
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    let pose =
        Affine2::from_scale_angle_translation(Vec2::new(scale, 1.0), 0.0, Vec2::X * translation);
    let mesh = ExtractedMesh2d {
        entity: Entity::PLACEHOLDER,
        instance: Mesh2d::new(handle),
        material: None,
        capture: None,
        geometry,
        revision: nara_asset::Assets::default().slot_revision(handle),
        image: None,
        affine: Affine2::IDENTITY,
        order: PainterOrder::default(),
        sort_offset: None,
        layers: RenderLayers::DEFAULT,
        unlit: true,
        pickable: false,
        palette: Some(vec![pose].into()),
        normal: NormalMapState::Absent,
        normal_scale: 1.0,
        surface: Default::default(),
    };
    assert!(MeshInstance::project(mapping, mesh.affine, &mesh).is_some());
    assert!(
        MeshInstance::project(mapping, Affine2::from_translation(Vec2::X * 1000.0), &mesh)
            .is_none()
    );
}
