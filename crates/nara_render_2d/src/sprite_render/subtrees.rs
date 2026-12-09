use nara_asset::{AssetServer, AssetStates, Assets};
use nara_ecs::{Entity, Has, Or, Query, Res, ResMut, Resource, SystemParam, With};
use nara_render_data::{CanvasGroup2d, ClipMask2d, MultiMesh2d, RenderLayers, Unlit2d};
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility};

use nara_render_core::image::{ImageAsset, PreparedImageSnapshot};

use super::NormalMapState;

#[derive(Clone)]
pub(crate) struct ExtractedMultiMesh2d {
    pub entity: Entity,
    pub mesh: MultiMesh2d,
    pub global: GlobalTransform2d,
    pub layers: RenderLayers,
    pub unlit: bool,
    pub texture: Option<PreparedImageSnapshot>,
    pub normal: NormalMapState,
}

#[derive(Default, Resource)]
pub(crate) struct ExtractedSubtrees {
    pub multi_meshes: Vec<ExtractedMultiMesh2d>,
    pub has_effects: bool,
}

type MultiMeshes<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static MultiMesh2d,
        &'static GlobalTransform2d,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
        Has<Unlit2d>,
    ),
>;
type SubtreeEffects<'w, 's> = Query<'w, 's, (), Or<(With<CanvasGroup2d>, With<ClipMask2d>)>>;

#[derive(SystemParam)]
pub(super) struct SubtreeAssets<'w> {
    server: Option<Res<'w, AssetServer>>,
    images: Option<Res<'w, Assets<ImageAsset>>>,
    states: Option<Res<'w, AssetStates>>,
}

pub(super) fn extract_subtrees(
    mut extracted: ResMut<ExtractedSubtrees>,
    meshes: MultiMeshes,
    effects: SubtreeEffects,
    assets: SubtreeAssets,
) {
    extracted.has_effects = !effects.is_empty();
    extracted.multi_meshes.clear();
    let capture = |handle| {
        PreparedImageSnapshot::capture(handle, assets.images.as_deref()?, assets.states.as_deref()?)
    };
    let resolve = |product| {
        assets
            .server
            .as_ref()?
            .get_product_handle::<ImageAsset>(product)
    };
    for (entity, mesh, global, visibility, layers, unlit) in &meshes {
        if visibility.is_some_and(|visibility| !visibility.get())
            || mesh.instances.as_slice().is_empty()
            || !mesh.size.is_finite()
            || mesh.size.cmpeq(nara_core::Vec2::ZERO).any()
            || !mesh.z_order.is_finite()
        {
            continue;
        }
        let texture = if mesh.texture.is_some() || mesh.texture_source.is_some() {
            let Some(image) = mesh
                .texture
                .or_else(|| mesh.texture_source.and_then(resolve))
                .and_then(capture)
            else {
                continue;
            };
            Some(image)
        } else {
            None
        };
        let unlit = unlit || !mesh.lit;
        let normal = if unlit || (mesh.normal_map.is_none() && mesh.normal_map_source.is_none()) {
            NormalMapState::Absent
        } else {
            mesh.normal_map
                .or_else(|| mesh.normal_map_source.and_then(resolve))
                .and_then(capture)
                .map_or(NormalMapState::Pending, NormalMapState::Ready)
        };
        extracted.multi_meshes.push(ExtractedMultiMesh2d {
            entity,
            mesh: mesh.clone(),
            global: *global,
            layers: layers.copied().unwrap_or_default(),
            unlit,
            texture,
            normal,
        });
    }
}
