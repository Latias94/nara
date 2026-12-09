use std::collections::HashMap;

use nara_asset::{AssetLoadSet, AssetProductRef, AssetServer, AssetStates, Assets};
use nara_ecs::{
    Commands, Entity, Has, IntoScheduleConfigs, Local, Or, Query, Res, ResMut, Resource,
    SystemParam, With,
    bevy_ecs::{entity_disabling::Disabled, query::Allow},
};
use nara_render_data::{CanvasGroup2d, ClipMask2d, MultiMesh2d, RenderLayers, Unlit2d};
use nara_scene::{
    SceneUpdateSet,
    spatial::{GlobalTransform2d, InheritedVisibility},
};

use nara_render_core::image::{ImageAsset, PreparedImageSnapshot};

use crate::mesh2d::hydration::{AssetRequest, ready_product};

use super::NormalMapState;

pub(super) fn install(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
    app.init_resource::<ExtractedSubtrees>()?.add_systems(
        nara_app::CoreStage::TaskUpdate,
        request_multi_mesh_images
            .after(AssetLoadSet::Publish)
            .after(SceneUpdateSet),
    )?;
    Ok(())
}

#[derive(Default)]
struct ImageRequest {
    asset: Option<AssetRequest<ImageAsset>>,
    seen: bool,
}

fn request_multi_mesh_images(
    mut commands: Commands,
    meshes: Query<(Entity, &MultiMesh2d)>,
    server: Option<ResMut<AssetServer>>,
    images: Option<Res<Assets<ImageAsset>>>,
    states: Option<Res<AssetStates>>,
    mut requests: Local<HashMap<AssetProductRef, ImageRequest>>,
) {
    let (Some(mut server), Some(images), Some(states)) = (server, images, states) else {
        return;
    };
    for (entity, mesh) in &meshes {
        for reference in [
            mesh.texture
                .is_none()
                .then_some(mesh.texture_source)
                .flatten(),
            mesh.normal_map
                .is_none()
                .then_some(mesh.normal_map_source)
                .flatten(),
        ]
        .into_iter()
        .flatten()
        {
            let request = requests.entry(reference).or_default();
            if !std::mem::replace(&mut request.seen, true) {
                ready_product(
                    reference,
                    &mut request.asset,
                    &mut server,
                    &states,
                    &images,
                    &mut commands.entity(entity),
                );
            }
        }
    }
    requests.retain(|_, request| std::mem::take(&mut request.seen));
}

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
    pub has_groups: bool,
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
type SubtreeEffects<'w, 's> = Query<
    'w,
    's,
    Has<CanvasGroup2d>,
    (Allow<Disabled>, Or<(With<CanvasGroup2d>, With<ClipMask2d>)>),
>;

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
    extracted.has_groups = effects.iter().any(|group| group);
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
