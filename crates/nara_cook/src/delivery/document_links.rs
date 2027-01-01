use std::sync::OnceLock;

use nara_asset::{
    AssetDependencyEdge, AssetDependencyKind, AssetProductRef, AssetReferenceDemand, AssetSlot,
    NpakEntryKind, TextureRef,
};
use nara_audio::{AudioClipSource, AudioStreamPlayer};
use nara_render_data::{
    AtmosphereSettings, ColorGradingSettings, GpuParticleEmitter2d, LightSurface2d,
    LocalLightOptics2d, Mesh2dSource, MeshSkin2d, MultiMesh2d, ParticleEmitter2d, SplineTerrain2d,
};
#[cfg(feature = "schema-3d")]
use nara_render_data_3d::{
    BiomeScatter3d, CloudWeatherMap3d, DetailLayer3d, FoliageField3dSource, GpuParticleEmitter3d,
    IrradianceProbe3d, LightCookie3d, LightmapAtlas3d, LodGroup3d, MultiMesh3d, Terrain3dSource,
    WorldUi3d, WorldUiSource,
};
use nara_scene::{
    StreamingVolume3d, WorldPartitionGridSource,
    components::{
        AnimationSource, Links3d, SceneAssetLinks, SpriteAnimatorSource, SpriteSource,
        TilemapSource,
    },
    cooked::{
        CookedPrefab, CookedRegistry, CookedScene, CookedSceneError, PreparedScene,
        PreparedSceneRow, UnknownComponentPolicy,
    },
};

// Dependency edges are cached independently of the component schema fingerprint.
pub(crate) const LINK_VERSION: &str = "links5";

static LINK_REGISTRY: OnceLock<CookedRegistry> = OnceLock::new();

/// Returns the shared process-wide [`CookedRegistry`] covering every built-in and
/// delivery-known component with asset references, shared by source preview and Cook.
pub(crate) fn registry() -> Result<&'static CookedRegistry, CookedSceneError> {
    if let Some(cached) = LINK_REGISTRY.get() {
        return Ok(cached);
    }
    let mut built = CookedRegistry::new();
    #[cfg(any(feature = "schema-2d", feature = "schema-3d"))]
    built.register::<nara_camera_rig::AtmosphereVolume>()?;
    built
        .register_builtins()?
        .register::<AudioClipSource>()?
        .register::<AudioStreamPlayer>()?
        .register::<ColorGradingSettings>()?
        .register::<AtmosphereSettings>()?
        .register::<MeshSkin2d>()?
        .register::<GpuParticleEmitter2d>()?
        .register::<Mesh2dSource>()?
        .register::<MultiMesh2d>()?
        .register::<LocalLightOptics2d>()?
        .register::<LightSurface2d>()?
        .register::<SplineTerrain2d>()?
        .register::<ParticleEmitter2d>()?;
    #[cfg(feature = "schema-3d")]
    built
        .register::<BiomeScatter3d>()?
        .register::<CloudWeatherMap3d>()?
        .register::<DetailLayer3d>()?
        .register::<GpuParticleEmitter3d>()?
        .register::<LightmapAtlas3d>()?
        .register::<IrradianceProbe3d>()?
        .register::<LodGroup3d>()?
        .register::<MultiMesh3d>()?
        .register::<LightCookie3d>()?
        .register::<WorldUi3d>()?
        .register::<Terrain3dSource>()?
        .register::<FoliageField3dSource>()?;
    let _ = LINK_REGISTRY.set(built);
    Ok(LINK_REGISTRY
        .get()
        .expect("LINK_REGISTRY initialized immediately above"))
}

/// Visits every asset product dependency referenced by components on `row`.
///
/// Both source preview hot-reload and delivery Cook consume this single extractor so
/// preview mounts never drift behind delivery validation.
pub(crate) fn visit_component_links(
    row: &PreparedSceneRow<'_>,
    mut visit: impl FnMut(AssetProductRef, NpakEntryKind, AssetReferenceDemand),
) {
    let mut immediate = |_, reference, kind| {
        visit(reference, kind, AssetReferenceDemand::Immediate);
    };
    Links3d {
        skybox: row.get(),
        environment: row.get(),
        probe: row.get(),
        mesh: row.get(),
        material: row.get(),
        model: row.get(),
        collider: row.get(),
        sprite_3d: row.get(),
        billboard: row.get(),
        particles: row.get(),
        trail: row.get(),
        blade_trail: row.get(),
        decal: row.get(),
        vfx_effect: row.get(),
    }
    .visit(&mut immediate);
    #[cfg(feature = "schema-3d")]
    if let Some(layer) = row.get::<DetailLayer3d>() {
        layer.visit_asset_links(&mut immediate);
    }
    #[cfg(feature = "schema-3d")]
    if let Some(scatter) = row.get::<BiomeScatter3d>() {
        scatter.visit_asset_links(&mut immediate);
    }
    if let Some(source) = row.get::<SpriteSource>() {
        source.visit_asset_links(&mut immediate);
    }
    if let Some(terrain) = row.get::<SplineTerrain2d>() {
        terrain.visit_asset_links(&mut immediate);
    }
    if let Some(source) = row.get::<TilemapSource>() {
        source.visit_asset_links(&mut immediate);
    }
    if let Some(source) = row.get::<AnimationSource>() {
        source.visit_asset_links(&mut immediate);
    }
    if let Some(source) = row.get::<SpriteAnimatorSource>() {
        source.visit_asset_links(&mut immediate);
    }
    if let Some(source) = row.get::<AudioClipSource>() {
        source.visit_asset_links(&mut immediate);
    }
    #[cfg(feature = "schema-3d")]
    if let Some(emitter) = row.get::<GpuParticleEmitter3d>() {
        emitter.visit_asset_links(&mut immediate);
    }
    if let Some(optics) = row.get::<LocalLightOptics2d>() {
        optics.visit_asset_links(&mut immediate);
    }
    if let Some(surface) = row.get::<LightSurface2d>() {
        surface.visit_asset_links(&mut immediate);
    }
    for image in [
        row.get::<MeshSkin2d>()
            .and_then(|skin| skin.normal_map.as_ref()?.product_ref()),
        row.get::<GpuParticleEmitter2d>()
            .and_then(|emitter| emitter.texture.as_ref().and_then(AssetSlot::product_ref)),
        row.get::<ParticleEmitter2d>()
            .and_then(|particles| particles.config.texture),
    ]
    .into_iter()
    .flatten()
    {
        visit(image, NpakEntryKind::Image, AssetReferenceDemand::Immediate);
    }
    visit_rgba8_links(row, |image| {
        visit(image, NpakEntryKind::Image, AssetReferenceDemand::Immediate)
    });
    #[cfg(feature = "schema-3d")]
    {
        let terrain = row.get::<Terrain3dSource>();
        for heightfield in [
            terrain.and_then(|source| source.heightfield),
            row.get::<FoliageField3dSource>()
                .and_then(|source| source.heightfield),
        ]
        .into_iter()
        .flatten()
        {
            visit(
                heightfield,
                NpakEntryKind::Heightfield,
                AssetReferenceDemand::Immediate,
            );
        }
        if let Some(multi) = row.get::<MultiMesh3d>() {
            for mesh in std::iter::once(&multi.mesh)
                .chain(multi.lods.iter().map(|lod| &lod.mesh))
                .chain(multi.shadow_proxy.iter())
                .filter_map(AssetSlot::product_ref)
            {
                visit(mesh, NpakEntryKind::Mesh, AssetReferenceDemand::Immediate);
            }
            if let Some(material) = multi.material.as_ref().and_then(AssetSlot::product_ref) {
                visit(
                    material,
                    NpakEntryKind::Material3d,
                    AssetReferenceDemand::Immediate,
                );
            }
        }
    }
    if let Some(stream) = row.get::<AudioStreamPlayer>()
        && let Some(clip) = stream.clip
    {
        visit(
            AssetProductRef::primary(clip),
            NpakEntryKind::Audio,
            AssetReferenceDemand::Deferred,
        );
    }
    #[cfg(feature = "schema-3d")]
    {
        if let Some(lod) = row.get::<LodGroup3d>() {
            for level in &lod.levels {
                if let Some(mesh) = level.mesh.product_ref() {
                    visit(mesh, NpakEntryKind::Mesh, AssetReferenceDemand::Immediate);
                }
                if let Some(material) = level.material.as_ref().and_then(AssetSlot::product_ref) {
                    visit(
                        material,
                        NpakEntryKind::Material3d,
                        AssetReferenceDemand::Immediate,
                    );
                }
            }
        }
        if let Some(ui) = row.get::<WorldUi3d>()
            && let WorldUiSource::Document {
                asset: document, ..
            } = &ui.source
        {
            visit(
                *document,
                NpakEntryKind::FretBundle,
                AssetReferenceDemand::Immediate,
            );
        }
    }
    if let Some(mesh) = row.get::<Mesh2dSource>() {
        visit(
            mesh.mesh,
            NpakEntryKind::Mesh2d,
            AssetReferenceDemand::Immediate,
        );
        if let Some(texture) = mesh.texture {
            visit(
                texture,
                NpakEntryKind::Image,
                AssetReferenceDemand::Immediate,
            );
        }
    }
    if let Some(mesh) = row.get::<MultiMesh2d>() {
        for image in [
            mesh.texture.as_ref().and_then(TextureRef::product_ref),
            mesh.normal_map.as_ref().and_then(AssetSlot::product_ref),
        ]
        .into_iter()
        .flatten()
        {
            visit(image, NpakEntryKind::Image, AssetReferenceDemand::Immediate);
        }
    }
    let cells = row
        .get::<WorldPartitionGridSource>()
        .into_iter()
        .flat_map(|grid| {
            grid.cells
                .iter()
                .flat_map(|cell| std::iter::once(cell.scene).chain(cell.hlod_scene))
        });
    let volumes = row
        .get::<StreamingVolume3d>()
        .into_iter()
        .flat_map(|volume| volume.scenes.iter().copied());
    for scene in cells.chain(volumes) {
        visit(
            AssetProductRef::primary(scene),
            NpakEntryKind::Scene,
            AssetReferenceDemand::Deferred,
        );
    }
}

/// Consumers whose runtime loaders read exact RGBA8 pixels. The weather map
/// also accepts BC, but RGBA8 is common to every delivery target.
pub(crate) fn visit_rgba8_links(
    row: &PreparedSceneRow<'_>,
    mut visit: impl FnMut(AssetProductRef),
) {
    if let Some(image) = row
        .get::<AtmosphereSettings>()
        .and_then(|settings| settings.lut.as_ref()?.image().product_ref())
    {
        visit(image);
    }
    for image in row
        .get::<ColorGradingSettings>()
        .into_iter()
        .flat_map(ColorGradingSettings::lut_products)
        .flatten()
    {
        visit(image);
    }
    #[cfg(feature = "schema-3d")]
    for image in [
        row.get::<CloudWeatherMap3d>()
            .and_then(|map| map.image.as_ref()?.product_ref()),
        row.get::<LightCookie3d>()
            .and_then(|cookie| cookie.texture.as_ref()?.product_ref()),
    ]
    .into_iter()
    .flatten()
    {
        visit(image);
    }
    #[cfg(feature = "schema-3d")]
    if let Some(terrain) = row.get::<Terrain3dSource>() {
        for layer in &terrain.settings.layers {
            for texture in [
                layer.albedo_texture.as_ref(),
                layer.normal_texture.as_ref(),
                layer.ao_roughness_height_texture.as_ref(),
            ]
            .into_iter()
            .flatten()
            .filter_map(AssetSlot::product_ref)
            {
                visit(texture);
            }
        }
    }
}

pub(crate) fn dependency_edges(
    kind: NpakEntryKind,
    bytes: &[u8],
) -> Result<Vec<AssetDependencyEdge>, CookedSceneError> {
    let registry = registry()?;
    fn edges(prepared: &PreparedScene<'_>) -> Vec<AssetDependencyEdge> {
        let mut edges = Vec::new();
        for row in prepared.rows() {
            visit_component_links(&row, |reference, kind, demand| {
                let edge = match demand {
                    AssetReferenceDemand::Immediate => AssetDependencyKind::Hard,
                    AssetReferenceDemand::Deferred => AssetDependencyKind::Weak,
                };
                edges.push(AssetDependencyEdge::new(reference, Some(kind), edge));
            });
        }
        edges
    }
    if kind == NpakEntryKind::Scene {
        let scene = CookedScene::parse(bytes)?;
        Ok(edges(&scene.prepare_with_policy(
            registry,
            UnknownComponentPolicy::Skip,
        )?))
    } else {
        let prefab = CookedPrefab::parse(bytes)?;
        Ok(edges(&prefab.prepare_template(
            registry,
            UnknownComponentPolicy::Skip,
        )?))
    }
}

#[test]
fn partition_links_require_scene_products_for_both_layers() {
    use nara_reflect::ComponentSchemaCatalog;
    use nara_scene::{
        WorldPartitionCellSource,
        authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
        cook::cook_flattened_scene,
    };
    let [detail, proxy] = [1, 2].map(|b| nara_core::AssetId::try_from_bytes([b; 16]).unwrap());
    let mut row = SceneEntity::new(
        "0193f100-2222-7000-8000-000000000003".parse().unwrap(),
        "Grid",
    );
    row.set(&WorldPartitionGridSource {
        cells: vec![WorldPartitionCellSource {
            scene: detail,
            hlod_scene: Some(proxy),
            coord: nara_core::IVec3::ZERO,
            bounds: None,
            priority: 0,
        }],
        ..Default::default()
    })
    .unwrap();
    let mut doc = SceneDocument::new("0193f100-2222-7000-8000-000000000004".parse().unwrap());
    doc.entities.push(row);
    let schemas =
        ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap();
    let cooked = cook_flattened_scene(&doc, &schemas).unwrap();
    assert_eq!(
        dependency_edges(NpakEntryKind::Scene, &cooked.bytes).unwrap(),
        [detail, proxy].map(|id| AssetDependencyEdge::new(
            AssetProductRef::primary(id),
            Some(NpakEntryKind::Scene),
            AssetDependencyKind::Weak
        ))
    );
}
