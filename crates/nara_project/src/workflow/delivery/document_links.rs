use nara_asset::{
    AssetDependencyEdge, AssetDependencyKind, AssetProductRef, AssetReferenceDemand, NpakEntryKind,
};
use nara_render_data::{GpuParticleEmitter2d, MeshSkin2d};
use nara_scene::{
    StreamingVolume3d, WorldPartitionGridSource,
    cooked::{
        CookedPrefab, CookedRegistry, CookedScene, CookedSceneError, PreparedScene,
        PreparedSceneRow, UnknownComponentPolicy,
    },
};

pub(in crate::workflow) fn registry() -> Result<CookedRegistry, CookedSceneError> {
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()?
        .register::<MeshSkin2d>()?
        .register::<GpuParticleEmitter2d>()?;
    Ok(registry)
}

pub(in crate::workflow) fn component_links<'row>(
    row: &PreparedSceneRow<'row>,
) -> impl Iterator<Item = (AssetProductRef, NpakEntryKind, AssetReferenceDemand)> + use<'row> {
    let images = [
        row.get::<MeshSkin2d>()
            .and_then(|skin| skin.normal_map_source),
        row.get::<GpuParticleEmitter2d>()
            .and_then(|emitter| emitter.texture_source),
    ]
    .into_iter()
    .flatten()
    .map(|image| (image, NpakEntryKind::Image, AssetReferenceDemand::Immediate));
    let cells = row
        .get::<WorldPartitionGridSource>()
        .into_iter()
        .flat_map(|grid| grid.cells.iter().map(|cell| cell.scene));
    let volumes = row
        .get::<StreamingVolume3d>()
        .into_iter()
        .flat_map(|volume| volume.scenes.iter().copied());
    images.chain(cells.chain(volumes).map(|scene| {
        (
            AssetProductRef::primary(scene),
            NpakEntryKind::Scene,
            AssetReferenceDemand::Deferred,
        )
    }))
}

pub(in crate::workflow) fn dependency_edges(
    kind: NpakEntryKind,
    bytes: &[u8],
) -> Result<Vec<AssetDependencyEdge>, CookedSceneError> {
    let registry = registry()?;
    fn edges(prepared: &PreparedScene<'_>) -> Vec<AssetDependencyEdge> {
        prepared
            .rows()
            .flat_map(|row| component_links(&row))
            .map(|(reference, kind, demand)| {
                let edge = match demand {
                    AssetReferenceDemand::Immediate => AssetDependencyKind::Hard,
                    AssetReferenceDemand::Deferred => AssetDependencyKind::Weak,
                };
                AssetDependencyEdge::new(reference, Some(kind), edge)
            })
            .collect()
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
