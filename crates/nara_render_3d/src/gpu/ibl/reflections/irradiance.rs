use std::cmp::Reverse;

use bytemuck::{Pod, Zeroable};
use nara_core::BoundingSphere;
use nara_ecs::{Entity, EntityRef, World};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Frustum, GlobalTransform, InheritedVisibility};

use nara_render_data_3d::IrradianceProbe3d;

use super::ProbeBox;
use nara_ecs::CachedQuery;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct IrradianceProbeData {
    // Inverse box axes in xyz; the world-space distances from the center to the faces in w.
    world_to_box: [[f32; 4]; 3],
    center_blend: [f32; 4],
    view_mask: [u32; 4],
    sh: [[f32; 4]; 9],
}

pub(in crate::gpu) struct IrradianceProbe {
    order: (Reverse<i32>, Entity),
    pub(in crate::gpu) bounds: BoundingSphere,
    data: IrradianceProbeData,
}

impl IrradianceProbe {
    pub(in crate::gpu) const STRIDE: usize = size_of::<IrradianceProbeData>();

    pub(in crate::gpu) fn bytes(&self) -> &[u8] {
        bytemuck::bytes_of(&self.data)
    }

    pub(in crate::gpu) fn views(&self) -> u32 {
        self.data.view_mask[0]
    }
}

type ProbeQuery = (
    EntityRef<'static>,
    &'static GlobalTransform,
    &'static IrradianceProbe3d,
);

#[derive(Default)]
pub(in crate::gpu) struct IrradianceExtractor {
    query: CachedQuery<ProbeQuery>,
}

impl IrradianceExtractor {
    pub(in crate::gpu) fn capture(
        &mut self,
        world: &World,
        views: &[Option<(RenderLayers, Frustum)>],
        probes: &mut Vec<IrradianceProbe>,
    ) {
        for (entity_ref, transform, probe) in self.query.iter(world) {
            let entity = entity_ref.id();
            let layers = entity_ref.get::<RenderLayers>();
            let visibility = entity_ref.get::<InheritedVisibility>();
            if !probe.enabled
                || !probe.blend_distance.is_finite()
                || probe.blend_distance < 0.0
                || !probe.intensity.is_finite()
                || probe.intensity < 0.0
                || visibility.is_some_and(|visibility| !visibility.get())
            {
                continue;
            }
            let pose = world
                .get_resource::<nara_render_data::CameraPresentationPoses>()
                .map_or_else(
                    || transform.affine(),
                    |poses| poses.resolve(entity, transform),
                );
            let Some(volume) = ProbeBox::new(pose.into(), probe.half_extents) else {
                continue;
            };
            let layers = layers.copied().unwrap_or_default();
            let mut view_mask = 0;
            for (index, view) in views.iter().enumerate() {
                if let Some((view_layers, frustum)) = view
                    && view_layers.intersects(layers)
                    && frustum.intersects_sphere(volume.bounds)
                {
                    view_mask |= 1 << index;
                }
            }
            if view_mask == 0 {
                continue;
            }
            let sh = *probe.sh.scale(probe.intensity).coefficients();
            if !sh
                .iter()
                .flatten()
                .all(|coefficient| coefficient.is_finite())
            {
                continue;
            }
            let world_to_box = volume.world_to_box;
            let transpose = world_to_box.transpose();
            // The length of an inverse row is how fast local distance changes along
            // that face's world-space normal, including nonuniform scale and shear.
            let mut axes = [[0.0; 4]; 3];
            for (index, axis) in axes.iter_mut().enumerate() {
                let distance = transpose.col(index).as_dvec3().length().recip() as f32;
                *axis = world_to_box.col(index).extend(distance).to_array();
            }
            probes.push(IrradianceProbe {
                order: (Reverse(probe.priority), entity),
                bounds: volume.bounds,
                data: IrradianceProbeData {
                    world_to_box: axes,
                    center_blend: volume
                        .bounds
                        .center()
                        .extend(probe.blend_distance)
                        .to_array(),
                    view_mask: [view_mask, 0, 0, 0],
                    sh: sh.map(|[r, g, b]| [r, g, b, 0.0]),
                },
            });
        }
        probes.sort_unstable_by_key(|probe| probe.order);
    }
}
