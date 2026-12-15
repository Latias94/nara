use bytemuck::{Pod, Zeroable};
use nara_core::Vec3;
use nara_render_core::{Extent2d, gpu::PooledTextureDescriptor};

use crate::{DdgiCascade3d, DdgiVolume3d};

pub(super) const WARMUP_FRAMES: u32 = 13;
pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const SLOTS: [[&str; 2]; 2] = [
    ["nara.gi.ddgi.near.irradiance", "nara.gi.ddgi.near.distance"],
    ["nara.gi.ddgi.far.irradiance", "nara.gi.ddgi.far.distance"],
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Layout {
    pub(super) cascade: DdgiCascade3d,
    pub(super) oct: [u32; 2],
}

impl Layout {
    pub(super) fn pair(volume: DdgiVolume3d) -> [Self; 2] {
        [volume.near, volume.far].map(|cascade| Self {
            cascade,
            oct: [volume.irradiance_oct_size, volume.distance_oct_size],
        })
    }

    pub(super) fn textures(self, index: usize) -> [(&'static str, PooledTextureDescriptor); 2] {
        std::array::from_fn(|map| {
            let stride = self.oct[map] + 2;
            let counts = self.cascade.counts;
            let extent = Extent2d::new(counts.x * stride, counts.y * counts.z * stride)
                .expect("nonempty probe lattice");
            (
                SLOTS[index][map],
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    ..PooledTextureDescriptor::target(extent, FORMAT)
                },
            )
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct LatticeUniform {
    first_probe_spacing: [f32; 4],
    counts: [u32; 4],
    scroll: [i32; 4],
    shift: [i32; 4],
    oct_phase_valid: [u32; 4],
    blending: [f32; 4],
}

impl LatticeUniform {
    pub(super) fn set_adaptive_strength(&mut self, strength: f32) {
        self.blending[2] = strength;
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct State {
    pub(super) layout: Layout,
    first: [i64; 3],
    warmup: u32,
    phase: u32,
}

impl State {
    pub(super) fn advance(
        layout: Layout,
        absolute_origin: [f64; 3],
        anchor: Vec3,
        eye: Vec3,
        previous: Option<Self>,
        hysteresis: f32,
    ) -> (Self, LatticeUniform) {
        let anchor = anchor.to_array();
        let eye = eye.to_array();
        let counts = layout.cascade.counts.to_array();
        let spacing = layout.cascade.spacing;
        let spacing_f64 = f64::from(spacing);
        let absolute_anchor =
            std::array::from_fn::<_, 3, _>(|i| absolute_origin[i] + f64::from(anchor[i]));
        let first = std::array::from_fn(|i| {
            let cell = ((absolute_origin[i] + f64::from(eye[i])) / spacing_f64).round() as i64;
            cell.saturating_sub(i64::from(counts[i] / 2))
        });
        let previous = previous.filter(|state| state.layout == layout);
        let shift = previous.map_or([0; 3], |state| {
            std::array::from_fn(|i| {
                let limit = i64::from(counts[i]);
                first[i].saturating_sub(state.first[i]).clamp(-limit, limit) as i32
            })
        });
        let warmup = if shift == [0; 3] {
            previous.map_or(0, |state| (state.warmup + 1).min(WARMUP_FRAMES))
        } else {
            0
        };
        let phase = previous.map_or(0, |state| (state.phase + 1) % 4);
        let blend = if warmup < WARMUP_FRAMES {
            // Every probe is refreshed at least three times before steady-state blending.
            hysteresis.min(0.45 * warmup as f32 / (WARMUP_FRAMES - 1) as f32)
        } else {
            hysteresis
        };
        let uniform = LatticeUniform {
            first_probe_spacing: [
                (first[0] as f64 * spacing_f64 - absolute_anchor[0]) as f32,
                (first[1] as f64 * spacing_f64 - absolute_anchor[1]) as f32,
                (first[2] as f64 * spacing_f64 - absolute_anchor[2]) as f32,
                spacing,
            ],
            counts: [
                counts[0],
                counts[1],
                counts[2],
                counts.into_iter().product(),
            ],
            scroll: [
                first[0].rem_euclid(i64::from(counts[0])) as i32,
                first[1].rem_euclid(i64::from(counts[1])) as i32,
                first[2].rem_euclid(i64::from(counts[2])) as i32,
                0,
            ],
            shift: [shift[0], shift[1], shift[2], 0],
            oct_phase_valid: [
                layout.oct[0],
                layout.oct[1],
                phase,
                u32::from(previous.is_some()),
            ],
            blending: [blend, spacing * 3.0, 0.0, 0.0],
        };
        (
            Self {
                layout,
                first,
                warmup,
                phase,
            },
            uniform,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitized_lattices_strictly_enclose_the_eye() {
        for count in [0, 2, 3, 4, 5, 16] {
            let volume = DdgiVolume3d {
                near: DdgiCascade3d {
                    counts: nara_core::UVec3::splat(count),
                    spacing: 2.0,
                },
                ..Default::default()
            }
            .sanitized();
            let [layout, _] = Layout::pair(volume);
            assert_eq!(layout.cascade.counts.min_element(), count.max(3));
            for sign in [-1.0, 1.0] {
                for fraction in [0.0, 0.24, 0.5, 0.99] {
                    let eye = Vec3::new(0.0, 1.0, sign) * (10.0 + fraction);
                    let anchor = eye + Vec3::Z * sign * 0.25;
                    let (_, lattice) = State::advance(layout, [0.0; 3], anchor, eye, None, 0.0);
                    let [x, y, z, spacing] = lattice.first_probe_spacing;
                    let first = Vec3::new(x, y, z);
                    let last = first + (layout.cascade.counts.as_vec3() - Vec3::ONE) * spacing;
                    assert!((eye - anchor).cmpgt(first).all() && (eye - anchor).cmplt(last).all());
                }
            }
        }
    }

    #[test]
    fn scroll_uses_absolute_cells_and_explicit_warmup() {
        let volume = DdgiVolume3d::default();
        for layout in Layout::pair(volume) {
            let origin = [16_777_216.0, 0.0, 0.0];
            let (mut state, initial) = State::advance(
                layout,
                origin,
                Vec3::ZERO,
                Vec3::ZERO,
                None,
                volume.hysteresis,
            );
            assert_eq!(initial.oct_phase_valid[3], 0);
            for frame in 1..=WARMUP_FRAMES {
                let (next, uniform) = State::advance(
                    layout,
                    origin,
                    Vec3::ZERO,
                    Vec3::ZERO,
                    Some(state),
                    volume.hysteresis,
                );
                assert_eq!(next.warmup, frame);
                assert_eq!(next.phase, frame % 4);
                assert_eq!(
                    uniform.blending[0] == volume.hysteresis,
                    frame == WARMUP_FRAMES
                );
                state = next;
            }
            let rebased = [origin[0] + 128.0, 0.0, 0.0];
            let local_eye = Vec3::new(-128.0, 0.0, 0.0);
            let (same, uniform) = State::advance(
                layout,
                rebased,
                local_eye,
                local_eye,
                Some(state),
                volume.hysteresis,
            );
            assert_eq!(uniform.shift, [0; 4]);
            assert_eq!(uniform.first_probe_spacing, initial.first_probe_spacing);
            let moved = local_eye + Vec3::X * layout.cascade.spacing;
            let (shifted, uniform) =
                State::advance(layout, rebased, moved, moved, Some(same), volume.hysteresis);
            assert_eq!(uniform.shift, [1, 0, 0, 0]);
            assert_eq!(shifted.warmup, 0);
            assert_eq!(uniform.oct_phase_valid[3], 1);
        }
    }
}
