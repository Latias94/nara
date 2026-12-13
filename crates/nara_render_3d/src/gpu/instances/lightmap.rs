use nara_ecs::{EntityRef, World};
use nara_scene::{LiveEntityAddress, SceneInstanceId, SceneManager, SceneMember, spatial::ChildOf};

use crate::{
    Lightmap3d, Lightmap3dSource, LightmapAtlas3d, LightmapUvRect, LightmapUvSet, ModelNode3d,
    ModelScene3d,
};

pub(in crate::gpu) struct DrawLightmap {
    pub(in crate::gpu) atlas: LightmapAtlas3d,
    pub(in crate::gpu) instance: Option<SceneInstanceId>,
    pub(in crate::gpu) layer: u32,
    pub(in crate::gpu) uv_rect: LightmapUvRect,
    pub(in crate::gpu) uv_set: LightmapUvSet,
    pub(in crate::gpu) intensity: f32,
    pub(in crate::gpu) replaces_diffuse_ibl: bool,
}

pub(in crate::gpu) fn has_lightmaps(world: &World) -> bool {
    world.component_id::<Lightmap3d>().is_some()
        || world.component_id::<Lightmap3dSource>().is_some()
}

pub(super) fn draw_lightmap(world: &World, entity: EntityRef<'_>) -> Option<DrawLightmap> {
    if let Some(lightmap) = bound_lightmap(world, entity) {
        return Some(lightmap);
    }
    let mut parent = entity.get::<ChildOf>();
    for _ in 0..world.entities().len() {
        let ancestor = parent?.parent();
        let ancestor = world.get_entity(ancestor).ok()?;
        if (ancestor.contains::<ModelNode3d>() || ancestor.contains::<ModelScene3d>())
            && let Some(lightmap) = bound_lightmap(world, ancestor)
        {
            return Some(lightmap);
        }
        parent = ancestor.get::<ChildOf>();
    }
    None
}

fn bound_lightmap(world: &World, entity: EntityRef<'_>) -> Option<DrawLightmap> {
    if let Some(map) = entity.get::<Lightmap3d>() {
        return Some(DrawLightmap {
            atlas: map.atlas.as_ref().clone(),
            instance: entity.get::<SceneMember>().map(|member| member.0),
            layer: map.layer,
            uv_rect: map.uv_rect,
            uv_set: map.uv_set,
            intensity: map.intensity,
            replaces_diffuse_ibl: map.replaces_diffuse_ibl,
        });
    }
    let map = entity.get::<Lightmap3dSource>()?;
    let address = LiveEntityAddress {
        instance: entity.get::<SceneMember>()?.0,
        entity: map.atlas?,
    };
    let atlas = world
        .get_resource::<SceneManager>()?
        .resolve_live_entity(world, address)?;
    Some(DrawLightmap {
        atlas: world.get::<LightmapAtlas3d>(atlas)?.clone(),
        instance: Some(address.instance),
        layer: map.layer,
        uv_rect: map.uv_rect,
        uv_set: map.uv_set,
        intensity: map.intensity,
        replaces_diffuse_ibl: map.replaces_diffuse_ibl,
    })
}
