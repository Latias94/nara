use super::*;
use nara_render_data_3d::{CameraOcclusionFade3d, ViewOcclusionFades3d};

// Only the shared prefix owns material references, pose extraction and LOD identity.
// A faded view redirects whole host spans to the suffix after morph packing.
#[derive(Default)]
pub(super) struct FadeSlots {
    starts: HashMap<(RenderViewId, usize), usize>,
    indices: Vec<usize>,
    shadows: HashSet<RenderViewId>,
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

    pub(super) fn clear_fade_slots(&mut self) {
        let shared = self.order.len();
        if self.occlusion.indices.is_empty() {
            return;
        }
        self.draws.truncate(shared);
        self.data.truncate(shared);
        self.appearances.truncate(shared);
        self.dirty.retain(|&slot| slot < shared);
        self.dirty_appearances.retain(|&slot| slot < shared);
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
        let Some(fades) = world
            .get_resource::<ViewOcclusionFades3d>()
            .filter(|f| f.has_any_fades())
        else {
            return Ok(());
        };
        for (target, view, camera) in views.cameras() {
            let inherited = parent(camera);
            let (source, owner) = inherited.unwrap_or((view, camera));
            let component = world.get::<CameraOcclusionFade3d>(owner);
            let policy = fades.resolve_policy(source, owner, component);
            if component.is_some_and(|c| !c.enabled)
                || (inherited.is_some() && !policy.affect_planar_reflections)
                || !fades.has_fades_for(source, owner)
            {
                continue;
            }
            let mut hosts = self.order.as_slice();
            while let Some(&first) = hosts.first() {
                let draw = &self.draws[first];
                let (slots, rest) = hosts.split_at(self.host_len(draw));
                hosts = rest;
                let opacity = fades.resolve_opacity(source, owner, draw.entity);
                let shadow = policy.affect_shadows && self.casts_shadow(draw);
                if opacity >= 1.0 || (!shadow && !self.shows(target, view, draw)) {
                    continue;
                }
                let loss = ((1.0 - opacity) * 65535.0).round().max(1.0) as u32;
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
                    data.flags |= loss << 16;
                    self.draws.push(draw);
                    self.data.push(data);
                    self.appearances.push(self.appearances[base]);
                    self.occlusion.indices.push(slot);
                    self.dirty.insert(slot);
                    self.dirty_appearances.push(slot);
                }
            }
        }
        Ok(())
    }
}
