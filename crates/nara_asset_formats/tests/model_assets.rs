#![cfg(feature = "authoring")]

use nara_asset_core::AssetProductRef;
use nara_asset_formats::model::{ModelPrimitiveLod, ModelPrimitiveManifest};
use nara_core::Vec3;

#[test]
fn primitive_ron_defaults_to_no_bands_and_preserves_bounds() {
    let mesh = AssetProductRef::primary("0193f601-2100-7000-8000-000000000017".parse().unwrap());
    let old = format!(
        "ModelPrimitive(mesh:{},material:None)",
        ron::to_string(&mesh).unwrap()
    );
    let mut manifest: ModelPrimitiveManifest = ron::from_str(&old).unwrap();
    assert!(manifest.lods.is_empty());
    manifest.lods.push(ModelPrimitiveLod {
        mesh,
        triangle_count: 2,
        geometric_error: 0.,
        max_distance: Some(10.),
        bounds: nara_core::Aabb3d::new(Vec3::ZERO, Vec3::ONE),
    });
    assert_eq!(
        ron::from_str::<ModelPrimitiveManifest>(&ron::to_string(&manifest).unwrap()).unwrap(),
        manifest
    );
}
