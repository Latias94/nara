use super::*;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::foliage::feature) struct TrailUniform {
    pub(super) grid: [i32; 4],
    pub(super) params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::foliage::feature) struct TrailInteractor {
    pub(super) pos_radius: [f32; 4],
    pub(super) axis_half_height: [f32; 4],
    pub(super) motion_strength: [f32; 4],
}

const _: () = {
    assert!(size_of::<TrailUniform>() == 32);
    assert!(size_of::<TrailInteractor>() == 48);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::foliage::feature) struct TrailRingKey {
    pub(in crate::foliage::feature) view: RenderViewId,
    pub(in crate::foliage::feature) field: Entity,
    pub(super) terrain: Option<Entity>,
    pub(super) field_exempt: bool,
    pub(in crate::foliage::feature) origin_exempt: bool,
}

impl TrailRingKey {
    pub(in crate::foliage::feature) fn for_field(
        source: TrailViewSource,
        field: crate::foliage::feature::ResolvedField<'_>,
    ) -> Self {
        Self {
            view: source.view,
            origin_exempt: source.origin_exempt,
            field: field.surface.entity,
            field_exempt: field.surface.origin_exempt,
            terrain: field.terrain.map(|t| t.material.entity),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::foliage::feature) struct TrailViewSource {
    pub(in crate::foliage::feature) view: RenderViewId,
    pub(in crate::foliage::feature) origin_exempt: bool,
}

#[derive(Clone)]
pub(in crate::foliage::feature) struct TrailSampleBinding {
    pub(in crate::foliage::feature) view: wgpu::TextureView,
    pub(in crate::foliage::feature) residency: GpuAllocationId,
    pub(in crate::foliage::feature) slot_parity: usize,
    pub(in crate::foliage::feature) origin_world_xz: [f64; 2],
    pub(in crate::foliage::feature) extent_m: f32,
    pub(in crate::foliage::feature) trail_ref_y: f64,
    pub(in crate::foliage::feature) active: bool,
}
