use nara_asset::{
    ImportError, ImporterRegistry, MATERIAL_3D_EXTENSIONS, MATERIAL_3D_IMPORTER, NpakEntryKind,
    model::{Material3dAsset, Material3dDescriptor},
};

use super::utf8;

pub(super) fn register(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    super::register(
        importers,
        MATERIAL_3D_IMPORTER,
        MATERIAL_3D_EXTENSIONS,
        "nara.material-3d.nmat.v2",
        64 * 1024,
        NpakEntryKind::Material3d,
        |bytes, _| {
            let descriptor: Material3dDescriptor =
                nara_asset::parse_authoring_ron(utf8(bytes)?).map_err(ImportError::adapter)?;
            let material = Material3dAsset::new(descriptor).map_err(ImportError::adapter)?;
            Ok((
                material.encode_cooked().map_err(ImportError::adapter)?,
                material
                    .dependencies()
                    .map(|(reference, _)| reference)
                    .collect(),
            ))
        },
    )
}

#[cfg(test)]
mod tests {
    use nara_asset::{
        AssetMeta, AssetProductRef, ImportContext, ImporterRegistry, NpakEntryKind,
        model::{MToonOutlineWidthMode, Material3dAsset, ShadingModel3d, TextureUvSet},
    };
    use nara_core::{LinearRgb, Vec2};

    use super::*;

    fn import_mat3d(ron: &str) -> Result<nara_asset::ImportedBundle, ImportError> {
        let mut registry = ImporterRegistry::new();
        register(&mut registry)?;
        let meta = AssetMeta::from_ron(
            r#"(id: "0193a100-1111-7000-8000-000000000701", importer: "nara.material-3d", settings: ())"#,
        )
        .unwrap();
        let ctx = ImportContext::new(&meta, "test");
        registry.import(ron.as_bytes(), &ctx)
    }

    #[test]
    fn imports_mtoon_mat3d_ron_with_textures_and_outline() {
        let shade_id = "0193a100-1111-7000-8000-000000000702";
        let matcap_id = "0193a100-1111-7000-8000-000000000703";
        let ron = format!(
            r#"(
                shading_model: MToon,
                mtoon: Some((
                    shade_color: (r: 0.4, g: 0.3, b: 0.5),
                    shading_toony: 0.85,
                    outline_width_mode: WorldCoordinates,
                    outline_width_factor: 0.015,
                    transparent_with_z_write: true,
                    render_queue_offset: -2,
                    shade_color_texture: Some((
                        texture: (source: "{shade_id}", product: (kind: "primary")),
                        uv_set: Uv1,
                        uv_transform: (offset: (0.1, 0.2), scale: (2.0, 2.0), rotation: 0.25),
                    )),
                    matcap_texture: Some((
                        texture: (source: "{matcap_id}", product: (kind: "primary")),
                    )),
                )),
            )"#
        );
        let bundle = import_mat3d(&ron).unwrap();
        let primary = bundle.primary();
        assert_eq!(primary.kind, NpakEntryKind::Material3d);
        let shade_ref = AssetProductRef::primary(shade_id.parse().unwrap());
        let matcap_ref = AssetProductRef::primary(matcap_id.parse().unwrap());
        assert_eq!(primary.dependencies, vec![shade_ref, matcap_ref]);

        let material = Material3dAsset::from_cooked(&primary.bytes).unwrap();
        let desc = material.descriptor();
        assert_eq!(desc.shading_model, ShadingModel3d::MToon);
        let mtoon = desc.mtoon.as_deref().unwrap();
        assert_eq!(mtoon.shade_color, LinearRgb::new(0.4, 0.3, 0.5));
        assert_eq!(mtoon.shading_toony, 0.85);
        assert_eq!(
            mtoon.outline_width_mode,
            MToonOutlineWidthMode::WorldCoordinates
        );
        assert_eq!(mtoon.outline_width_factor, 0.015);
        assert!(mtoon.transparent_with_z_write);
        assert_eq!(mtoon.render_queue_offset, -2);
        let shade_tex = mtoon.shade_color_texture.as_ref().unwrap();
        assert_eq!(shade_tex.texture.product_ref(), Some(shade_ref));
        assert_eq!(shade_tex.uv_set, TextureUvSet::Uv1);
        assert_eq!(shade_tex.uv_transform.offset, Vec2::new(0.1, 0.2));
        assert_eq!(desc.required_uv_sets(), (false, true));
    }

    #[test]
    fn omitted_mtoon_rim_power_uses_vrm_default() {
        let bundle = import_mat3d("(shading_model: MToon, mtoon: Some(()))").unwrap();
        let material = Material3dAsset::from_cooked(&bundle.primary().bytes).unwrap();
        assert_eq!(
            material
                .descriptor()
                .mtoon
                .as_ref()
                .unwrap()
                .parametric_rim_fresnel_power,
            5.0
        );
    }

    #[test]
    fn rejects_mtoon_descriptor_on_pbr_and_unknown_fields() {
        assert!(import_mat3d("(shading_model: Pbr, mtoon: Some(()))").is_err());
        assert!(import_mat3d("(shading_model: MToon, mtoon: Some((bogus: 1)))").is_err());
    }
}
