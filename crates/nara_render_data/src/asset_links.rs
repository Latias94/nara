use crate::{
    GpuParticleEmitter2d, LightSurface2d, LocalLightOptics2d, Mesh2dSource, MeshSkin2d,
    MultiMesh2d, ParticleEmitter2d, TextureRef,
};
use nara_asset::{
    AssetSlot,
    NpakEntryKind::{Image, Mesh2d},
    image::ImageAsset,
};
use nara_scene::components::{SceneAssetLinkVisitor, SceneAssetLinks};

fn visit_image_slots<'a>(
    slots: impl IntoIterator<Item = (&'static str, &'a Option<AssetSlot<ImageAsset>>)>,
    visit: &mut SceneAssetLinkVisitor<'_>,
) {
    for (field, slot) in slots {
        if let Some(product) = slot.as_ref().and_then(AssetSlot::product_ref) {
            visit(field, product, Image);
        }
    }
}

impl SceneAssetLinks for LocalLightOptics2d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        visit_image_slots([("cookie", &self.cookie)], visit);
    }
}

impl SceneAssetLinks for LightSurface2d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        visit_image_slots(
            [
                ("normal_map", &self.normal_map),
                ("specular_roughness_map", &self.specular_roughness_map),
                ("mask_map", &self.mask_map),
            ],
            visit,
        );
    }
}

impl SceneAssetLinks for Mesh2dSource {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        visit("mesh", self.mesh, Mesh2d);
        if let Some(product) = self.texture {
            visit("texture", product, Image);
        }
    }
}

impl SceneAssetLinks for MeshSkin2d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let Some(product) = self.normal_map.as_ref().and_then(AssetSlot::product_ref) {
            visit("normal_map", product, Image);
        }
    }
}

impl SceneAssetLinks for MultiMesh2d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let Some(product) = self.texture.as_ref().and_then(TextureRef::product_ref) {
            visit("texture", product, Image);
        }
        if let Some(product) = self.normal_map.as_ref().and_then(AssetSlot::product_ref) {
            visit("normal_map", product, Image);
        }
    }
}

impl SceneAssetLinks for GpuParticleEmitter2d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let Some(product) = self.texture.as_ref().and_then(AssetSlot::product_ref) {
            visit("texture", product, Image);
        }
    }
}

impl SceneAssetLinks for ParticleEmitter2d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        if let Some(product) = self.config.texture {
            visit("config.texture", product, Image);
        }
    }
}

#[cfg(feature = "runtime")]
pub(super) fn register(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
    use crate::{LightSurface2d, LocalLightOptics2d, SplineTerrain2d};
    use nara_scene::register_scene_dependency_kinds;

    register_scene_dependency_kinds(app, SplineTerrain2d::visit_asset_links)?;
    register_scene_dependency_kinds(app, LocalLightOptics2d::visit_asset_links)?;
    register_scene_dependency_kinds(app, LightSurface2d::visit_asset_links)?;
    register_scene_dependency_kinds(app, Mesh2dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, MeshSkin2d::visit_asset_links)?;
    register_scene_dependency_kinds(app, MultiMesh2d::visit_asset_links)?;
    register_scene_dependency_kinds(app, GpuParticleEmitter2d::visit_asset_links)?;
    register_scene_dependency_kinds(app, ParticleEmitter2d::visit_asset_links)
}
