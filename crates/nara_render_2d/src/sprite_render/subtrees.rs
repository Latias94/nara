use std::collections::HashSet;

use nara_asset::{
    AssetLoadSet, AssetProductRef, AssetResolver, AssetServer, AssetSlot, AssetStates, Assets,
};
use nara_ecs::{
    Entity, Has, IntoScheduleConfigs, Local, Or, Query, Res, ResMut, Resource, SystemParam, With,
};
use nara_render_data::{
    BackBufferCopy2d, CanvasGroup2d, GpuParticleEmitter2d, LightSurface2d, MeshSkin2d, MultiMesh2d,
    RenderLayers, Unlit2d,
};
use nara_scene::{
    SceneUpdateSet,
    spatial::{GlobalTransform, InheritedVisibility},
};

use nara_render_core::image::{ImageAsset, PreparedImageResource, PreparedImageSnapshot};
use nara_render_data::{DynamicMesh2d, TextureRef};

use crate::material::ShaderMaterial2d;
use crate::mesh2d::{Mesh2d, Mesh2dSourceHydrationSet};
use crate::sprite::{PainterOrder, projected_sort_offset};

use super::{NormalMapState, PreparedTexture2d};

pub(super) fn install(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
    crate::mesh2d::extract::install_dynamic(app)?;
    app.init_resource::<ExtractedSubtrees>()?.add_systems(
        nara_app::CoreStage::TaskUpdate,
        request_draw_images
            .after(AssetLoadSet::Publish)
            .after(SceneUpdateSet)
            .after(Mesh2dSourceHydrationSet)
            .in_set(nara_scene::spatial::SpatialTaskSet::DrawImages),
    )?;
    Ok(())
}

type MeshDrawFilter = Or<(With<DynamicMesh2d>, With<Mesh2d>, With<MultiMesh2d>)>;

#[derive(SystemParam)]
struct DrawImageSources<'w, 's> {
    surfaces: Query<'w, 's, &'static LightSurface2d, MeshDrawFilter>,
    dynamic: Query<'w, 's, &'static DynamicMesh2d>,
    meshes: Query<'w, 's, &'static Mesh2d>,
    materials: Query<'w, 's, &'static ShaderMaterial2d, With<Mesh2d>>,
    multi_meshes: Query<'w, 's, &'static MultiMesh2d>,
    skins: Query<'w, 's, &'static MeshSkin2d>,
    emitters: Query<'w, 's, &'static GpuParticleEmitter2d>,
}

fn request_draw_images(
    sources: DrawImageSources,
    server: Option<ResMut<AssetServer>>,
    images: Option<Res<Assets<ImageAsset>>>,
    states: Option<Res<AssetStates>>,
    mut requested: Local<HashSet<AssetProductRef>>,
) {
    let (Some(mut server), Some(images), Some(states)) = (server, images, states) else {
        return;
    };
    requested.clear();
    let mesh_textures = sources
        .meshes
        .iter()
        .filter_map(|mesh| mesh.texture.as_ref().and_then(image_slot));
    let material_textures = sources
        .materials
        .iter()
        .flat_map(|material| material.textures().values())
        .filter_map(image_slot);
    let multi_mesh_textures = sources.multi_meshes.iter().flat_map(|mesh| {
        [
            mesh.texture.as_ref().and_then(image_slot),
            mesh.normal_map.as_ref(),
        ]
        .into_iter()
        .flatten()
    });
    let skin_normals = sources
        .skins
        .iter()
        .filter_map(|skin| skin.normal_map.as_ref());
    let particle_textures = sources
        .emitters
        .iter()
        .filter_map(|emitter| emitter.texture.as_ref());
    let surface_textures = sources
        .surfaces
        .iter()
        .flat_map(super::surface::image_slots);
    let dynamic_textures = sources
        .dynamic
        .iter()
        .flat_map(|mesh| &mesh.draws)
        .flat_map(|draw| {
            [
                image_slot(&draw.texture),
                draw.mask_texture.as_ref().and_then(image_slot),
                draw.normal_texture.as_ref(),
            ]
            .into_iter()
            .flatten()
        });
    for slot in mesh_textures
        .chain(dynamic_textures)
        .chain(material_textures)
        .chain(multi_mesh_textures)
        .chain(skin_normals)
        .chain(particle_textures)
        .chain(surface_textures)
    {
        if let Some(product) = AssetResolver::product_reference(slot, &server)
            && requested.insert(product)
        {
            let _ =
                AssetResolver::request_from(slot, &mut server, Some(&states), Some(&images), false);
        }
    }
}

fn image_slot(texture: &TextureRef) -> Option<&AssetSlot<ImageAsset>> {
    match texture {
        TextureRef::Image(image) => Some(image),
        TextureRef::RenderTarget(_) => None,
    }
}

#[derive(Clone)]
pub(crate) struct ExtractedMultiMesh2d {
    pub entity: Entity,
    pub mesh: MultiMesh2d,
    pub affine: nara_core::Affine2,
    pub order: PainterOrder,
    pub sort_offset: Option<f32>,
    pub layers: RenderLayers,
    pub unlit: bool,
    pub texture: Option<PreparedTexture2d>,
    pub normal: NormalMapState,
    pub surface: super::surface::CapturedSurface2d,
}

#[derive(Default, Resource)]
pub(crate) struct ExtractedSubtrees {
    pub multi_meshes: Vec<ExtractedMultiMesh2d>,
    pub has_effects: bool,
    pub has_groups: bool,
    pub copies: Vec<(PainterOrder, RenderLayers)>,
}

type MultiMeshes<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static MultiMesh2d,
        &'static GlobalTransform,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
        Has<Unlit2d>,
        Option<&'static nara_render_data::LightReceiver2d>,
        Option<&'static nara_render_data::LightSurface2d>,
        Option<&'static nara_render_data::Emissive2d>,
    ),
>;
type SubtreeEffects<'w, 's> =
    nara_ecs::InclusiveQuery<'w, 's, Has<CanvasGroup2d>, super::scene::CanvasEffects>;

#[derive(SystemParam)]
pub(crate) struct SubtreeAssets<'w> {
    server: Option<Res<'w, AssetServer>>,
    images: Option<Res<'w, Assets<ImageAsset>>>,
    states: Option<Res<'w, AssetStates>>,
}

impl SubtreeAssets<'_> {
    pub(crate) fn published<'a, T: nara_asset::Asset>(
        &self,
        assets: &'a Assets<T>,
        handle: nara_asset::Handle<T>,
    ) -> Option<&'a T> {
        crate::published_asset(assets, self.states.as_deref(), handle)
    }

    pub(crate) fn texture(
        &self,
        texture: Option<&TextureRef>,
    ) -> Option<Option<PreparedTexture2d>> {
        let Some(texture) = texture else {
            return Some(None);
        };
        Some(Some(match texture {
            TextureRef::Image(AssetSlot::Product(product)) => {
                PreparedTexture2d::Product(*product, self.snapshot(&AssetSlot::product(*product))?)
            }
            TextureRef::Image(AssetSlot::Handle(handle)) => {
                PreparedTexture2d::Image(self.snapshot(&AssetSlot::handle(*handle))?)
            }
            TextureRef::Image(AssetSlot::Inline(image)) => {
                PreparedTexture2d::Inline(PreparedImageResource::from_image(image))
            }
            TextureRef::RenderTarget(handle) => PreparedTexture2d::RenderTarget(*handle),
        }))
    }

    fn snapshot(&self, slot: &AssetSlot<ImageAsset>) -> Option<PreparedImageSnapshot> {
        let handle = AssetResolver::resolve_from(
            Some(slot),
            self.server.as_deref(),
            self.states.as_deref(),
            self.images.as_deref(),
        )
        .handle?;
        PreparedImageSnapshot::capture(handle, self.images.as_deref()?, self.states.as_deref()?)
    }

    pub(crate) fn image(
        &self,
        slot: Option<&AssetSlot<ImageAsset>>,
    ) -> Option<Option<PreparedImageResource>> {
        let Some(slot) = slot else {
            return Some(None);
        };
        AssetResolver::resolve_from(
            Some(slot),
            self.server.as_deref(),
            self.states.as_deref(),
            self.images.as_deref(),
        )
        .value
        .map(|image| Some(PreparedImageResource::from_image(image)))
    }

    pub(crate) fn normal(&self, slot: Option<&AssetSlot<ImageAsset>>) -> NormalMapState {
        match self.image(slot) {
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
    copies: Query<(
        &BackBufferCopy2d,
        Option<&RenderLayers>,
        Option<&InheritedVisibility>,
    )>,
    assets: SubtreeAssets,
    orders: crate::sprite::RenderOrderScene,
) {
    extracted.copies.clear();
    for (copy, layers, visibility) in &copies {
        if copy.enabled
            && copy.z.is_finite()
            && copy.sort_y.is_finite()
            && visibility.is_none_or(|v| v.get())
        {
            extracted.copies.push((
                PainterOrder {
                    layer: copy.layer,
                    z: copy.z,
                    sort_key: copy.sort_key,
                    sort_y: copy.sort_y,
                },
                layers.copied().unwrap_or_default(),
            ));
        }
    }
    extracted.has_effects = !effects.0.is_empty() || !extracted.copies.is_empty();
    extracted.has_groups = effects.0.iter().any(|group| group);
    extracted.multi_meshes.clear();
    for (entity, mesh, global, visibility, layers, unlit, receiver, surface, emissive) in &meshes {
        if visibility.is_some_and(|visibility| !visibility.get())
            || mesh.visible_instances().is_empty()
            || !mesh.size.is_finite()
            || mesh.size.cmpeq(nara_core::Vec2::ZERO).any()
            || !mesh.z_order.is_finite()
        {
            continue;
        }
        let Some(affine) = crate::projected_affine(global) else {
            continue;
        };
        let scene_order = orders.get(entity);
        let Some(order) = (PainterOrder {
            layer: mesh.layer,
            z: mesh.z_order,
            sort_key: 0,
            sort_y: 0.0,
        })
        .resolve(scene_order, affine) else {
            continue;
        };
        let Some(texture) = assets.texture(mesh.texture.as_ref()) else {
            continue;
        };
        let unlit = unlit || !mesh.lit;
        let normal = if unlit {
            NormalMapState::Absent
        } else {
            assets.normal(mesh.normal_map.as_ref())
        };
        let surface =
            super::surface::CapturedSurface2d::capture(receiver, surface, emissive, |slot| {
                assets.normal(Some(slot))
            });
        let normal = surface.normal_state(normal);
        extracted.multi_meshes.push(ExtractedMultiMesh2d {
            entity,
            mesh: mesh.clone(),
            affine,
            order,
            sort_offset: projected_sort_offset(scene_order, affine),
            layers: layers.copied().unwrap_or_default(),
            unlit,
            texture,
            normal,
            surface,
        });
    }
}
