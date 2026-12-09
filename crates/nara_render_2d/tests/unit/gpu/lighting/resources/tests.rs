use super::*;
use crate::shader::builtin::LIGHTING_2D;
use std::mem::{offset_of, size_of};

#[test]
fn storage_and_uniform_layouts_match_rust_packing() {
    for (source, name, size, offsets) in [
        (
            LIGHTING_2D,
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
            ][..],
        ),
        (
            LIGHTING_2D,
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
