//! Retain immutable geometry once per entity and resolve draw resources in source order.
use crate::{
    sprite::{PainterOrder, RenderOrderScene, projected_sort_offset},
    sprite_render::{
        NormalMapState, PreparedTexture2d, subtrees::SubtreeAssets, surface::CapturedSurface2d,
    },
};
use nara_core::Affine2;
use nara_ecs::{Entity, Has, Query, ResMut, Resource};
use nara_render_data::{
    DynamicGeometry2d, DynamicMesh2d, Emissive2d, LightReceiver2d, LightSurface2d, RenderLayers,
    Unlit2d,
};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};
use std::{ops::Range, sync::Arc};

#[derive(Default, Resource)]
pub(crate) struct DynamicScene {
    pub meshes: Vec<DynamicSource>,
    pub draws: Vec<DynamicResources>,
}
pub(crate) struct DynamicSource {
    pub entity: Entity,
    pub affine: Affine2,
    pub layers: RenderLayers,
    pub order: PainterOrder,
    pub sort_offset: Option<f32>,
    pub geometry: Arc<DynamicGeometry2d>,
    pub draws: Range<usize>,
}
#[derive(Clone)]
pub(crate) struct DynamicResources {
    pub ordinal: usize,
    pub texture: PreparedTexture2d,
    pub mask: Option<PreparedTexture2d>,
    pub normal: NormalMapState,
    pub unlit: bool,
    pub surface: CapturedSurface2d,
}

type Instances<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static DynamicMesh2d,
        &'static GlobalTransform,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
        Has<Unlit2d>,
        Option<&'static LightReceiver2d>,
        Option<&'static LightSurface2d>,
        Option<&'static Emissive2d>,
    ),
>;
pub(crate) fn extract(
    mut scene: ResMut<DynamicScene>,
    instances: Instances,
    assets: SubtreeAssets,
    orders: RenderOrderScene,
) {
    scene.meshes.clear();
    scene.draws.clear();
    for (entity, mesh, global, visible, layers, unlit, receiver, surface, emissive) in &instances {
        if mesh.draws.is_empty() || visible.is_some_and(|v| !v.get()) {
            continue;
        }
        let Some(affine) = crate::projected_affine(global) else {
            continue;
        };
        let inherited = orders.get(entity);
        let Some(order) = (PainterOrder {
            layer: 0,
            z: 0.,
            sort_key: 0,
            sort_y: 0.,
        })
        .resolve(inherited, affine) else {
            continue;
        };
        let surface = CapturedSurface2d::capture(receiver, surface, emissive, |slot| {
            assets.normal(Some(slot))
        });
        let start = scene.draws.len();
        for (ordinal, draw) in mesh.draws.iter().enumerate() {
            if draw.index_count == 0 {
                continue;
            }
            let Some(Some(texture)) = assets.texture(Some(&draw.texture)) else {
                continue;
            };
            let mask = match &draw.mask_texture {
                Some(mask_ref) => match assets.texture(Some(mask_ref)) {
                    Some(Some(prepared)) => Some(prepared),
                    _ => continue,
                },
                None => None,
            };
            let unlit = unlit || !draw.lit;
            let normal = if unlit {
                NormalMapState::Absent
            } else {
                surface.normal_state(assets.normal(draw.normal_texture.as_ref()))
            };
            scene.draws.push(DynamicResources {
                ordinal,
                texture,
                mask,
                normal,
                unlit,
                surface: surface.clone(),
            });
        }
        let end = scene.draws.len();
        if start < end {
            scene.meshes.push(DynamicSource {
                entity,
                affine,
                layers: layers.copied().unwrap_or_default(),
                order,
                sort_offset: projected_sort_offset(inherited, affine),
                geometry: mesh.snapshot(),
                draws: start..end,
            });
        }
    }
}
