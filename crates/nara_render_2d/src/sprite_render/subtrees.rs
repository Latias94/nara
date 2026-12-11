use std::collections::HashMap;

use nara_asset::{AssetLoadSet, AssetProductRef, AssetServer, AssetStates, Assets, Handle};
use nara_ecs::{
    Commands, Entity, Has, IntoScheduleConfigs, Local, Or, Query, Res, ResMut, Resource,
    SystemParam, With,
    bevy_ecs::{entity_disabling::Disabled, query::Allow},
};
use nara_render_data::{
    CanvasGroup2d, ClipMask2d, GpuParticleEmitter2d, MeshSkin2d, MultiMesh2d, RenderLayers, Unlit2d,
};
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
        request_draw_images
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

#[derive(SystemParam)]
struct DrawImageSources<'w, 's> {
    meshes: Query<'w, 's, (Entity, &'static MultiMesh2d)>,
    skins: Query<'w, 's, (Entity, &'static MeshSkin2d)>,
    emitters: Query<'w, 's, (Entity, &'static GpuParticleEmitter2d)>,
}

fn request_draw_images(
    mut commands: Commands,
    sources: DrawImageSources,
    server: Option<ResMut<AssetServer>>,
    images: Option<Res<Assets<ImageAsset>>>,
    states: Option<Res<AssetStates>>,
    mut requests: Local<HashMap<AssetProductRef, ImageRequest>>,
) {
    let (Some(mut server), Some(images), Some(states)) = (server, images, states) else {
        return;
    };
    let mesh_requests = sources.meshes.iter().flat_map(|(entity, mesh)| {
        [
            (entity, mesh.texture, mesh.texture_source),
            (entity, mesh.normal_map, mesh.normal_map_source),
        ]
    });
    let skin_requests = sources
        .skins
        .iter()
        .map(|(entity, skin)| (entity, skin.normal_map, skin.normal_map_source));
    let particle_requests = sources
        .emitters
        .iter()
        .map(|(entity, emitter)| (entity, emitter.texture, emitter.texture_source));
    for (entity, handle, reference) in mesh_requests.chain(skin_requests).chain(particle_requests) {
        let (None, Some(reference)) = (handle, reference) else {
            continue;
        };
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
pub(crate) struct SubtreeAssets<'w> {
    server: Option<Res<'w, AssetServer>>,
    images: Option<Res<'w, Assets<ImageAsset>>>,
    states: Option<Res<'w, AssetStates>>,
}

impl SubtreeAssets<'_> {
    pub(crate) fn image(
        &self,
        handle: Option<Handle<ImageAsset>>,
        product: Option<AssetProductRef>,
    ) -> Option<Option<PreparedImageSnapshot>> {
        if handle.is_none() && product.is_none() {
            return Some(None);
        }
        let handle = handle.or_else(|| self.server.as_ref()?.get_product_handle(product?))?;
        PreparedImageSnapshot::capture(handle, self.images.as_deref()?, self.states.as_deref()?)
            .map(Some)
    }

    pub(crate) fn normal(
        &self,
        handle: Option<Handle<ImageAsset>>,
        product: Option<AssetProductRef>,
    ) -> NormalMapState {
        match self.image(handle, product) {
            Some(None) => NormalMapState::Absent,
            Some(Some(image)) => NormalMapState::Ready(image),
            None => NormalMapState::Pending,
        }
    }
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
    for (entity, mesh, global, visibility, layers, unlit) in &meshes {
        if visibility.is_some_and(|visibility| !visibility.get())
            || mesh.instances.as_slice().is_empty()
            || !mesh.size.is_finite()
            || mesh.size.cmpeq(nara_core::Vec2::ZERO).any()
            || !mesh.z_order.is_finite()
        {
            continue;
        }
        let Some(texture) = assets.image(mesh.texture, mesh.texture_source) else {
            continue;
        };
        let unlit = unlit || !mesh.lit;
        let normal = if unlit {
            NormalMapState::Absent
        } else {
            assets.normal(mesh.normal_map, mesh.normal_map_source)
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
