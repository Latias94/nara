use super::*;
use crate::shader::builtin::LIGHTING_2D;
use std::mem::{offset_of, size_of};

#[test]
fn storage_and_uniform_layouts_match_rust_packing() {
    for (source, name, size, offsets) in [
        (
            LIGHTING_2D(),
            "Lighting",
            size_of::<LightingUniform>(),
            &[
                0,
                offset_of!(LightingUniform, world_to_clip),
                offset_of!(LightingUniform, viewport),
                offset_of!(LightingUniform, field),
                offset_of!(LightingUniform, ambient),
                offset_of!(LightingUniform, light_count),
                offset_of!(LightingUniform, field_extent),
                offset_of!(LightingUniform, directional_count),
                offset_of!(LightingUniform, _padding),
                offset_of!(LightingUniform, directional),
            ][..],
        ),
        (
            LIGHTING_2D(),
            "DirectionalLight",
            size_of::<GpuDirectionalLight>(),
            &[
                0,
                offset_of!(GpuDirectionalLight, distance),
                offset_of!(GpuDirectionalLight, angular_slope),
                offset_of!(GpuDirectionalLight, radiance),
                offset_of!(GpuDirectionalLight, _padding),
                offset_of!(GpuDirectionalLight, normal_direction),
            ][..],
        ),
        (
            LIGHTING_2D(),
            "LocalLight",
            size_of::<GpuLight>(),
            &[
                0,
                offset_of!(GpuLight, radius),
                offset_of!(GpuLight, source_radius),
                offset_of!(GpuLight, radiance),
                offset_of!(GpuLight, _padding),
                offset_of!(GpuLight, cone),
            ][..],
        ),
    ] {
        let shader = naga::front::wgsl::parse_str(source).unwrap();
        let types = shader
            .types
            .iter()
            .map(|(_, ty)| ty)
            .find(|ty| {
                ty.name.as_ref().is_some_and(|type_name| {
                    type_name == name || type_name.ends_with(&format!("_{name}"))
                })
            })
            .unwrap();
        let naga::TypeInner::Struct { span, members } = &types.inner else {
            panic!("expected a WGSL struct for {name}");
        };
        assert_eq!(*span as usize, size, "{name}");
        assert_eq!(
            &members
                .iter()
                .map(|member| member.offset as usize)
                .collect::<Vec<_>>()[..offsets.len()],
            offsets,
            "{name}"
        );
    }
}

#[test]
fn field_identity_ignores_lighting_but_tracks_geometry_bounds_and_resolution() {
    let data = || ViewData {
        uniform: LightingUniform::zeroed(),
        lights: vec![],
        contours: vec![vec![Vec2::ZERO, Vec2::X, Vec2::Y]],
        tile_bytes: 4,
    };
    let base = data();
    let mut other = data();
    other.uniform.ambient = [0.5; 3];
    other.lights.push(GpuLight::zeroed());
    assert!(base.same_field(&other));
    other.contours[0][1].x += 1.;
    assert!(!base.same_field(&other));
    let mut moved = data();
    moved.uniform.field[0] = 1.;
    assert!(!base.same_field(&moved));
    let mut resized = data();
    resized.uniform.field_extent = [16, 16];
    assert!(!base.same_field(&resized));
}

#[test]
fn full_light_budget_fits_core_storage_and_shader_tile_stride() {
    let limits = wgpu::Limits::default();
    let axis = 8192;
    let grid = tile_grid(ViewportRect::new(0, 0, axis, axis).unwrap());
    let masks = u64::from(grid[0]) * u64::from(grid[1]) * u64::from(TILE_WORDS) * 4;
    assert_eq!(masks, 32 * 1024 * 1024);
    for size in [masks, (MAX_LIGHTS_2D * size_of::<GpuLight>()) as u64] {
        assert!(
            size <= limits
                .max_storage_buffer_binding_size
                .min(limits.max_buffer_size)
        );
    }
    let shader = include_str!("../../../../../shaders/render2d/lighting_data.wesl");
    assert!(shader.contains(&format!("const WORDS_PER_TILE = {TILE_WORDS}u;")));
}
