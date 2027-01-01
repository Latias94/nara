//! Authored products only. Inline assets and runtime handles have no scene dependency.
use crate::{
    CloudWeatherMap3d, FoliageField3dSource, LightCookie3d, LodGroup3d, MultiMesh3d,
    Terrain3dSource, WorldUi3d, WorldUiSource,
};
use nara_asset::{
    AssetSlot,
    NpakEntryKind::{self, FretBundle, Heightfield, Image, Mesh},
};
use nara_scene::components::{SceneAssetLinkVisitor, SceneAssetLinks};

impl SceneAssetLinks for LightCookie3d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let Some(image) = self.texture.as_ref().and_then(AssetSlot::product_ref) {
            visit("texture", image, Image);
        }
    }
}
impl SceneAssetLinks for CloudWeatherMap3d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let Some(image) = self.image.as_ref().and_then(AssetSlot::product_ref) {
            visit("image", image, Image);
        }
    }
}
impl SceneAssetLinks for LodGroup3d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        for level in &self.levels {
            if let Some(mesh) = level.mesh.product_ref() {
                visit("levels.mesh", mesh, Mesh);
            }
            if let Some(material) = level.material.as_ref().and_then(AssetSlot::product_ref) {
                visit("levels.material", material, NpakEntryKind::Material3d);
            }
        }
    }
}
impl SceneAssetLinks for MultiMesh3d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let Some(mesh) = self.mesh.product_ref() {
            visit("mesh", mesh, Mesh);
        }
        if let Some(material) = self.material.as_ref().and_then(AssetSlot::product_ref) {
            visit("material", material, NpakEntryKind::Material3d);
        }
        for lod in &self.lods {
            if let Some(material) = lod.material.as_ref().and_then(AssetSlot::product_ref) {
                visit("lods.material", material, NpakEntryKind::Material3d);
            }
            if let Some(mesh) = lod.mesh.product_ref() {
                visit("lods.mesh", mesh, Mesh);
            }
        }
        if let Some(mesh) = self.shadow_proxy.as_ref().and_then(AssetSlot::product_ref) {
            visit("shadow_proxy", mesh, Mesh);
        }
    }
}
impl SceneAssetLinks for crate::BiomeScatter3d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        for rule in &self.species {
            for (name, product, kind) in [
                ("species.mesh", rule.mesh, Mesh),
                ("species.lod1", rule.lod1, Mesh),
                ("species.lod2", rule.lod2, Mesh),
                ("species.material", rule.material, NpakEntryKind::Material3d),
                ("species.impostor", rule.impostor, Mesh),
                (
                    "species.impostor_material",
                    rule.impostor_material,
                    NpakEntryKind::Material3d,
                ),
            ] {
                if let Some(product) = product {
                    visit(name, product, kind);
                }
            }
        }
    }
}
impl SceneAssetLinks for Terrain3dSource {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let Some(field) = self.heightfield {
            visit("heightfield", field, Heightfield);
        }
        for layer in &self.settings.layers {
            for (field, slot) in [
                ("settings.layers.albedo_texture", &layer.albedo_texture),
                ("settings.layers.normal_texture", &layer.normal_texture),
                (
                    "settings.layers.ao_roughness_height_texture",
                    &layer.ao_roughness_height_texture,
                ),
            ] {
                if let Some(image) = slot.as_ref().and_then(AssetSlot::product_ref) {
                    visit(field, image, Image);
                }
            }
        }
    }
}
impl SceneAssetLinks for FoliageField3dSource {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let Some(field) = self.heightfield {
            visit("heightfield", field, Heightfield);
        }
    }
}
impl SceneAssetLinks for WorldUi3d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let WorldUiSource::Document { asset, .. } = self.source {
            visit("source.asset", asset, FretBundle);
        }
    }
}

#[cfg(feature = "runtime")]
pub(super) fn register_optional(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
    use nara_scene::register_optional_scene_dependencies;
    // Unlike dependency kinds, optional visitors are appended on registration.
    #[derive(nara_ecs::Resource)]
    struct Installed;
    if app.world().contains_resource::<Installed>() {
        return Ok(());
    }
    register_optional_scene_dependencies::<LightCookie3d, nara_asset::image::ImageAsset>(
        app,
        Image,
        |cookie, visit| {
            cookie.visit_asset_links(&mut |_, product, _| visit(product));
        },
    )?;
    register_optional_scene_dependencies::<MultiMesh3d, nara_asset::model::MeshAsset>(
        app,
        Mesh,
        |multi, visit| {
            if let Some(proxy) = multi.shadow_proxy.as_ref().and_then(AssetSlot::product_ref) {
                visit(proxy);
            }
        },
    )?;
    app.world_mut()?.insert_resource(Installed);
    Ok(())
}

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use super::*;
    use crate::{GpuParticleEmitter3d, LodLevel3d, MultiMeshLod3d, WorldUiResolution};
    use nara_asset::AssetProductRef;

    fn links(
        component: &impl SceneAssetLinks,
    ) -> Vec<(&'static str, AssetProductRef, NpakEntryKind)> {
        let mut links = Vec::new();
        component.visit_asset_links(&mut |field, product, kind| links.push((field, product, kind)));
        links
    }

    #[test]
    fn product_visitors_cover_nested_layers_lods_and_optional_fallbacks() {
        let product = |b| AssetProductRef::from_bytes([b; 32]).unwrap();
        let (a, b, c) = (product(1), product(2), product(3));
        assert_eq!(
            links(&LightCookie3d::from_asset(a)),
            [("texture", a, Image)]
        );
        assert!(links(&LightCookie3d::default()).is_empty());
        let cloud = CloudWeatherMap3d {
            image: Some(b.into()),
            ..Default::default()
        };
        assert_eq!(links(&cloud), [("image", b, Image)]);
        let mut terrain = Terrain3dSource {
            heightfield: Some(a),
            ..Default::default()
        };
        terrain.settings.layers[1].albedo_texture = Some(b.into());
        terrain.settings.layers[2].normal_texture = Some(c.into());
        assert_eq!(
            links(&terrain),
            [
                ("heightfield", a, Heightfield),
                ("settings.layers.albedo_texture", b, Image),
                ("settings.layers.normal_texture", c, Image)
            ]
        );
        assert_eq!(
            links(&FoliageField3dSource {
                heightfield: Some(a),
                ..Default::default()
            }),
            [("heightfield", a, Heightfield)]
        );
        let group = LodGroup3d {
            levels: vec![LodLevel3d {
                mesh: a.into(),
                material: Some(b.into()),
                max_distance: None,
            }],
            ..Default::default()
        };
        assert_eq!(
            links(&group),
            [
                ("levels.mesh", a, Mesh),
                ("levels.material", b, NpakEntryKind::Material3d)
            ]
        );
        let multi = MultiMesh3d::new(a, Default::default())
            .with_lods([MultiMeshLod3d {
                material: Some(a.into()),
                mesh: b.into(),
                min_distance: 4.,
                max_screen_fraction: None,
            }])
            .with_shadow_proxy(c);
        assert_eq!(
            links(&multi),
            [
                ("mesh", a, Mesh),
                ("lods.material", a, NpakEntryKind::Material3d),
                ("lods.mesh", b, Mesh),
                ("shadow_proxy", c, Mesh)
            ]
        );
        let ui = WorldUi3d::from_document(
            c,
            nara_core::Vec2::ONE,
            WorldUiResolution {
                width: 32,
                height: 32,
            },
        );
        assert_eq!(links(&ui), [("source.asset", c, FretBundle)]);
        let particles = GpuParticleEmitter3d {
            mesh: Some(a),
            atlas_texture: Some(c),
            ..Default::default()
        };
        assert_eq!(
            links(&particles),
            [("mesh", a, Mesh), ("atlas_texture", c, Image)]
        );
        let scatter = crate::BiomeScatter3d {
            seed: 1,
            species: vec![crate::BiomeSpeciesRule3d {
                mesh: Some(a),
                lod1: Some(b),
                lod2: Some(c),
                material: Some(a),
                impostor: Some(b),
                impostor_material: Some(c),
                ..Default::default()
            }],
        };
        assert_eq!(
            links(&scatter),
            [
                ("species.mesh", a, Mesh),
                ("species.lod1", b, Mesh),
                ("species.lod2", c, Mesh),
                ("species.material", a, NpakEntryKind::Material3d),
                ("species.impostor", b, Mesh),
                ("species.impostor_material", c, NpakEntryKind::Material3d),
            ]
        );
    }
}
