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
    // Spare integer lanes preserve the stock/RT layout and exact frame bits.
    pub(super) fn set_tracing(&mut self, mask: u8, frame: u32) {
        self.scroll[3] = i32::from(mask);
        self.shift[3] = frame as i32;
    }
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
        let counts = layout.cascade.counts.to_array();
        let spacing = layout.cascade.spacing;
        let spacing_f64 = f64::from(spacing);
        let limit = (1i64 << 52) as f64;
        let locate = || {
            let mut first = [0; 3];
            let mut origin = Vec3::ZERO;
            for i in 0..3 {
                let offset = absolute_origin[i];
                let cell = (offset + f64::from(eye[i])) / spacing_f64;
                if !((offset / spacing_f64).abs() < limit && cell.abs() < limit) {
                    return None;
                }
                first[i] = cell.round() as i64 - i64::from(counts[i] / 2);
                origin[i] =
                    ((first[i] as f64).mul_add(spacing_f64, -offset) - f64::from(anchor[i])) as f32;
            }
            origin.is_finite().then_some((first, origin, previous))
        };
        let (first, origin, previous) = locate().unwrap_or(([0; 3], Vec3::ZERO, None));
        let previous = previous.filter(|state| state.layout == layout);
        let shift = previous.map_or([0; 3], |state| {
            std::array::from_fn(|i| {
                let limit = i64::from(counts[i]);
                first[i].saturating_sub(state.first[i]).clamp(-limit, limit) as i32
            })
        });
        // Entering cells bypass history independently. Scrolling should not age retained cells backwards.
        let warmup = previous.map_or(0, |state| (state.warmup + 1).min(WARMUP_FRAMES));
        let phase = previous.map_or(0, |state| (state.phase + 1) % 4);
        let blend = hysteresis * (warmup as f32 / WARMUP_FRAMES as f32);
        let uniform = LatticeUniform {
            first_probe_spacing: origin.extend(spacing).to_array(),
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
    fn invalid_coordinates_reset_history_and_keep_probe_positions_finite() {
        let layout = Layout::pair(DdgiVolume3d::default())[0];
        let previous = State::advance(layout, [0.; 3], Vec3::ZERO, Vec3::ZERO, None, 0.9).0;
        for (origin, eye) in [
            ([f64::NAN; 3], Vec3::ZERO),
            ([0.; 3], Vec3::splat(f32::INFINITY)),
        ] {
            let (state, uniform) =
                State::advance(layout, origin, Vec3::ZERO, eye, Some(previous), 0.9);
            assert_eq!(state.warmup, 0);
            assert_eq!(uniform.oct_phase_valid[3], 0);
            assert!(uniform.first_probe_spacing.into_iter().all(f32::is_finite));
        }
    }
    #[test]
    fn unrepresentable_cells_reset_history_before_narrowing() {
        let layout = Layout::pair(DdgiVolume3d::default())[0];
        let previous = State::advance(layout, [0.; 3], Vec3::ZERO, Vec3::ZERO, None, 0.).0;
        for offset in [
            f64::MAX,
            f64::NAN,
            (1i64 << 52) as f64 * f64::from(layout.cascade.spacing),
        ] {
            let (_, packed) = State::advance(
                layout,
                [offset; 3],
                Vec3::ZERO,
                Vec3::ZERO,
                Some(previous),
                1.,
            );
            assert_eq!(packed.oct_phase_valid[3], 0);
            assert!(packed.first_probe_spacing.into_iter().all(f32::is_finite));
        }
    }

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
            let mut previous_blend = 0.;
            for frame in 1..=WARMUP_FRAMES {
                let (next, uniform) = State::advance(
                    layout,
                    origin,
                    Vec3::ZERO,
                    Vec3::ZERO,
                    Some(state),
                    volume.hysteresis,
                );
                assert!(
                    (uniform.blending[0]
                        - previous_blend
                        - volume.hysteresis / WARMUP_FRAMES as f32)
                        .abs()
                        < 1e-6
                );
                previous_blend = uniform.blending[0];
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
            assert_eq!(shifted.warmup, WARMUP_FRAMES);
            assert_eq!(uniform.blending[0], volume.hysteresis);
            let (reset, _) = State::advance(layout, rebased, moved, moved, None, volume.hysteresis);
            assert_eq!(reset.warmup, 0);
            assert_eq!(uniform.oct_phase_valid[3], 1);
        }
    }
}
