use nara_asset::{
    AssetDependencyEdge, AssetDependencyKind, AssetProductRef, AssetReferenceDemand, AssetSlot,
    NpakEntryKind,
};
use nara_audio::AudioClipSource;
use nara_render_data::{
    CloudWeatherMap3d, ColorGradingSettings, GpuParticleEmitter2d, GpuParticleEmitter3d, MeshSkin2d,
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

pub(crate) fn registry() -> Result<CookedRegistry, CookedSceneError> {
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()?
        .register::<AudioClipSource>()?
        .register::<CloudWeatherMap3d>()?
        .register::<ColorGradingSettings>()?
        .register::<MeshSkin2d>()?
        .register::<GpuParticleEmitter2d>()?
        .register::<GpuParticleEmitter3d>()?;
    Ok(registry)
}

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
        billboard: row.get(),
        particles: row.get(),
        trail: row.get(),
    }
    .visit(&mut immediate);
    if let Some(source) = row.get::<SpriteSource>() {
        source.visit_asset_links(&mut immediate);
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
        immediate(
            "clip",
            AssetProductRef::primary(source.clip),
            NpakEntryKind::Audio,
        );
    }
    if let Some(emitter) = row.get::<GpuParticleEmitter3d>() {
        emitter.visit_asset_links(&mut immediate);
    }
    for image in [
        row.get::<CloudWeatherMap3d>()
            .and_then(|map| map.image.as_ref()?.product_ref()),
        row.get::<MeshSkin2d>()
            .and_then(|skin| skin.normal_map.as_ref()?.product_ref()),
        row.get::<GpuParticleEmitter2d>()
            .and_then(|emitter| emitter.texture.as_ref().and_then(AssetSlot::product_ref)),
    ]
    .into_iter()
    .chain(
        row.get::<ColorGradingSettings>()
            .into_iter()
            .flat_map(ColorGradingSettings::lut_products),
    )
    .flatten()
    {
        visit(image, NpakEntryKind::Image, AssetReferenceDemand::Immediate);
    }
    let cells = row
        .get::<WorldPartitionGridSource>()
        .into_iter()
        .flat_map(|grid| grid.cells.iter().map(|cell| cell.scene));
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
            &registry,
            UnknownComponentPolicy::Skip,
        )?))
    } else {
        let prefab = CookedPrefab::parse(bytes)?;
        Ok(edges(&prefab.prepare_template(
            &registry,
            UnknownComponentPolicy::Skip,
        )?))
    }
}
