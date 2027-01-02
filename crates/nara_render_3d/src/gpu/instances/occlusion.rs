use super::*;
use nara_render_data_3d::{
    CameraOcclusionFade3d, TacticalCutawayReceiver3d, TacticalCutawaySettings3d,
    ViewOcclusionFades3d,
};
use nara_scene::spatial::Children;

use crate::{ModelNode3d, ModelScene3d};

// Only the shared prefix owns material references, pose extraction and LOD identity.
// A faded view redirects whole host spans to the suffix after morph packing.
#[derive(Default)]
pub(super) struct FadeSlots {
    starts: HashMap<(RenderViewId, usize), usize>,
    indices: Vec<usize>,
    shadows: HashSet<RenderViewId>,
    cutaway_entities: HashSet<(RenderViewId, Entity)>,
}

fn capture_cutaway_receivers(world: &World) -> HashMap<Entity, TacticalCutawayReceiver3d> {
    let mut receivers = HashMap::new();
    let mut scopes = HashMap::new();
    for entity_ref in world.iter_entities() {
        let Some(&receiver) = entity_ref.get::<TacticalCutawayReceiver3d>() else {
            continue;
        };
        let entity = entity_ref.id();
        receivers.insert(entity, receiver);
        if entity_ref.contains::<ModelScene3d>() || entity_ref.contains::<ModelNode3d>() {
            scopes.insert(entity, receiver);
        }
    }
    let mut pending = Vec::new();
    let mut visited = HashSet::new();
    for (&root, &receiver) in &scopes {
        if let Some(children) = world.get::<Children>(root) {
            pending.extend(children.iter().copied());
        }
        while let Some(entity) = pending.pop() {
            if !scopes.contains_key(&entity) && visited.insert(entity) {
                receivers.entry(entity).or_insert(receiver);
                if let Some(children) = world.get::<Children>(entity) {
                    pending.extend(children.iter().copied());
                }
            }
        }
    }
    receivers
}

impl InstanceTable {
    pub(in crate::gpu) fn view_slots<'a>(
        &'a self,
        view: RenderViewId,
        slots: &'a [usize],
        shadow: bool,
    ) -> &'a [usize] {
        let fades = &self.occlusion;
        if fades.starts.is_empty() || (shadow && !self.has_shadow_fades(view)) {
            return slots;
        }
        match slots
            .first()
            .and_then(|&first| fades.starts.get(&(view, first)))
        {
            Some(&start) => &fades.indices[start..start + slots.len()],
            None => slots,
        }
    }

    pub(in crate::gpu) fn has_shadow_fades(&self, view: RenderViewId) -> bool {
        self.occlusion.shadows.contains(&view)
    }

    pub(in crate::gpu) fn is_cutaway_active(&self, view: RenderViewId, entity: Entity) -> bool {
        self.occlusion.cutaway_entities.contains(&(view, entity))
    }

    pub(super) fn clear_fade_slots(&mut self) {
        self.occlusion.cutaway_entities.clear();
        let shared = self.order.len();
        if self.occlusion.indices.is_empty() {
            return;
        }
        self.draws.truncate(shared);
        self.data.truncate(shared);
        self.appearances.truncate(shared);
        self.dirty.retain(|&slot| slot < shared);
        self.dirty_appearances.retain(|&slot| slot < shared);
        self.lightmap_slots.retain(|&slot| slot < shared);
        self.dirty_lightmaps.retain(|&slot| slot < shared);
        self.occlusion.starts.clear();
        self.occlusion.indices.clear();
        self.occlusion.shadows.clear();
    }

    pub(super) fn extract_fades(
        &mut self,
        world: &World,
        views: &LodViews,
        parent: impl Fn(Entity) -> Option<(RenderViewId, Entity)>,
    ) -> Result<(), &'static str> {
        const CAPACITY: &str = "3D view occlusion slots";
        let fades = world
            .get_resource::<ViewOcclusionFades3d>()
            .filter(|f| f.has_any_fades());
        let any_cutaway = views.cameras().any(|(_, _, camera)| {
            let owner = parent(camera).map_or(camera, |(_, owner)| owner);
            world
                .get::<TacticalCutawaySettings3d>(owner)
                .is_some_and(TacticalCutawaySettings3d::is_active)
        });
        if fades.is_none() && !any_cutaway {
            return Ok(());
        }
        let receivers = any_cutaway.then(|| capture_cutaway_receivers(world));
        for (target, view, camera) in views.cameras() {
            let inherited = parent(camera);
            let (source, owner) = inherited.unwrap_or((view, camera));
            let component = world.get::<CameraOcclusionFade3d>(owner);
            let policy = fades.map_or_else(
                || {
                    component
                        .copied()
                        .map(CameraOcclusionFade3d::view_policy)
                        .unwrap_or_default()
                },
                |f| f.resolve_policy(source, owner, component),
            );
            let view_has_fades = fades.is_some_and(|f| {
                !component.is_some_and(|c| !c.enabled)
                    && (inherited.is_none() || policy.affect_planar_reflections)
                    && f.has_fades_for(source, owner)
            });
            let cutaway = if inherited.is_some() {
                None
            } else {
                world
                    .get::<TacticalCutawaySettings3d>(owner)
                    .copied()
                    .filter(TacticalCutawaySettings3d::is_active)
            };
            if !view_has_fades && cutaway.is_none() {
                continue;
            }
            let floor_on = cutaway.is_some_and(|c| c.floor_active());
            let sightline_on = cutaway.is_some_and(|c| c.sightline_active());
            if let Some(map) = receivers.as_ref()
                && (floor_on || sightline_on)
            {
                for (&entity, &receiver) in map {
                    if (floor_on && receiver.floor_cutaway)
                        || (sightline_on && receiver.sightline_peel)
                    {
                        self.occlusion.cutaway_entities.insert((view, entity));
                    }
                }
            }
            let mut hosts = self.order.as_slice();
            while let Some(&first) = hosts.first() {
                let draw = &self.draws[first];
                let (slots, rest) = hosts.split_at(self.host_len(draw));
                hosts = rest;
                let opacity = if view_has_fades {
                    fades
                        .expect("view fades active")
                        .resolve_opacity(source, owner, draw.entity)
                } else {
                    1.0
                };
                let mut cutaway_flags = 0u32;
                if let Some(map) = receivers.as_ref()
                    && let Some(&receiver) = map.get(&draw.entity)
                {
                    if floor_on && receiver.floor_cutaway {
                        cutaway_flags |= pod::CUTAWAY_FLOOR_RECEIVER;
                    }
                    if sightline_on && receiver.sightline_peel {
                        cutaway_flags |= pod::CUTAWAY_SIGHTLINE_RECEIVER;
                    }
                }
                let faded = opacity < 1.0;
                if !faded && cutaway_flags == 0 {
                    continue;
                }
                let shadow = faded && policy.affect_shadows && self.casts_shadow(draw);
                if !shadow && !self.shows(target, view, draw) {
                    continue;
                }
                let loss = if faded {
                    ((1.0 - opacity) * 65535.0).round().max(1.0) as u32
                } else {
                    0
                };
                self.draws.try_reserve(slots.len()).map_err(|_| CAPACITY)?;
                self.data.try_reserve(slots.len()).map_err(|_| CAPACITY)?;
                self.appearances
                    .try_reserve(slots.len())
                    .map_err(|_| CAPACITY)?;
                self.occlusion
                    .indices
                    .try_reserve(slots.len())
                    .map_err(|_| CAPACITY)?;
                self.occlusion
                    .starts
                    .insert((view, first), self.occlusion.indices.len());
                if shadow {
                    self.occlusion.shadows.insert(view);
                }
                for &base in slots {
                    let slot = self.draws.len();
                    let mut draw = self.draws[base].clone();
                    draw.dithered = true;
                    let mut data = self.data[base];
                    data.flags |= (loss << 16) | cutaway_flags;
                    let has_lightmap = draw.lightmap.is_some();
                    self.draws.push(draw);
                    self.data.push(data);
                    self.appearances.push(self.appearances[base]);
                    self.occlusion.indices.push(slot);
                    self.dirty.insert(slot);
                    self.dirty_appearances.push(slot);
                    if has_lightmap {
                        self.lightmap_slots.insert(slot);
                    }
                    if self.dirty_lightmaps.contains(&base) {
                        self.dirty_lightmaps.insert(slot);
                    }
                }
            }
        }
        Ok(())
    }
}
