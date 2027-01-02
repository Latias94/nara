use nara_ecs::{EntityRef, World};
use nara_scene::{LiveEntityAddress, SceneInstanceId, SceneManager, SceneMember, spatial::ChildOf};

use nara_render_data_3d::{
    Lightmap3d, Lightmap3dSource, LightmapAtlas3d, LightmapUvRect, LightmapUvSet,
    model_scene::{ModelNode3d, ModelScene3d},
};

#[derive(Clone)]
pub(in crate::gpu) struct DrawLightmap {
    pub(in crate::gpu) atlas: LightmapAtlas3d,
    pub(in crate::gpu) instance: Option<SceneInstanceId>,
    pub(in crate::gpu) layer: u32,
    pub(in crate::gpu) uv_rect: LightmapUvRect,
    pub(in crate::gpu) uv_set: LightmapUvSet,
    pub(in crate::gpu) intensity: f32,
    pub(in crate::gpu) replaces_diffuse_ibl: bool,
    pub(in crate::gpu) shadowmask_lights: [[u32; 4]; 4],
}

fn precompute_shadowmask_lights(
    atlas: &LightmapAtlas3d,
    instance: Option<SceneInstanceId>,
) -> [[u32; 4]; 4] {
    let mut lights = [[0; 4]; 4];
    for (channel, &uuid) in lights
        .iter_mut()
        .zip(&atlas.page_layout().shadowmask_lights)
    {
        *channel = crate::gpu::lightmap::shadowmask_key(instance, uuid);
    }
    lights
}

pub(in crate::gpu) fn has_lightmaps(world: &World) -> bool {
    world.component_id::<Lightmap3d>().is_some()
        || world.component_id::<Lightmap3dSource>().is_some()
}

pub(super) fn draw_lightmap(
    world: &World,
    entity: EntityRef<'_>,
    unresolved: &mut bool,
) -> Option<DrawLightmap> {
    if let Some(lightmap) = bound_lightmap(world, entity, unresolved) {
        return Some(lightmap);
    }
    let mut parent = entity.get::<ChildOf>();
    for _ in 0..world.entities().len() {
        let ancestor = parent?.parent();
        let ancestor = world.get_entity(ancestor).ok()?;
        if (ancestor.contains::<ModelNode3d>() || ancestor.contains::<ModelScene3d>())
            && let Some(lightmap) = bound_lightmap(world, ancestor, unresolved)
        {
            return Some(lightmap);
        }
        parent = ancestor.get::<ChildOf>();
    }
    None
}

fn bound_lightmap(
    world: &World,
    entity: EntityRef<'_>,
    unresolved: &mut bool,
) -> Option<DrawLightmap> {
    if let Some(map) = entity.get::<Lightmap3d>() {
        let instance = entity.get::<SceneMember>().map(|member| member.0);
        let shadowmask_lights = precompute_shadowmask_lights(&map.atlas, instance);
        return Some(DrawLightmap {
            atlas: map.atlas.as_ref().clone(),
            instance,
            layer: map.layer,
            uv_rect: map.uv_rect,
            uv_set: map.uv_set,
            intensity: map.intensity,
            replaces_diffuse_ibl: map.replaces_diffuse_ibl,
            shadowmask_lights,
        });
    }
    let map = entity.get::<Lightmap3dSource>()?;
    let uuid = map.atlas?;
    let resolved = entity.get::<SceneMember>().and_then(|member| {
        let address = LiveEntityAddress {
            instance: member.0,
            entity: uuid,
        };
        let atlas = world
            .get_resource::<SceneManager>()?
            .resolve_live_entity(world, address)?;
        Some((address.instance, world.get::<LightmapAtlas3d>(atlas)?))
    });
    let Some((instance, atlas)) = resolved else {
        *unresolved = true;
        return None;
    };
    let shadowmask_lights = precompute_shadowmask_lights(atlas, Some(instance));
    Some(DrawLightmap {
        atlas: atlas.clone(),
        instance: Some(instance),
        layer: map.layer,
        uv_rect: map.uv_rect,
        uv_set: map.uv_set,
        intensity: map.intensity,
        replaces_diffuse_ibl: map.replaces_diffuse_ibl,
        shadowmask_lights,
    })
}

impl PartialEq for DrawLightmap {
    fn eq(&self, other: &Self) -> bool {
        self.atlas.generation() == other.atlas.generation()
            && self.instance == other.instance
            && self.layer == other.layer
            && self.uv_rect == other.uv_rect
            && self.uv_set == other.uv_set
            && self.intensity == other.intensity
            && self.replaces_diffuse_ibl == other.replaces_diffuse_ibl
    }
}
