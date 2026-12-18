//! Reflect the shipped shader variants only in tests. Particle compute and draw
//! reuse binding numbers, so count reachable globals separately for each entry.
use crate::shader::builtin;
use naga::{AddressSpace, ImageClass, ShaderStage, TypeInner, valid};

// Explicit layouts also charge unused entries to every visible stage.
pub(super) fn check_layout(name: &str, groups: &[&[wgpu::BindGroupLayoutEntry]]) {
    use wgpu::{BindingType, BufferBindingType, ShaderStages};
    for group in groups {
        assert!(
            group.len() <= 16,
            "{name} group has {} bindings",
            group.len()
        );
    }
    for stage in [
        ShaderStages::VERTEX,
        ShaderStages::FRAGMENT,
        ShaderStages::COMPUTE,
    ] {
        let mut counts = [0; 5];
        for entry in groups
            .iter()
            .flat_map(|g| g.iter())
            .filter(|e| e.visibility.contains(stage))
        {
            let category = match entry.ty {
                BindingType::Texture { .. } => 0,
                BindingType::Sampler(_) => 1,
                BindingType::Buffer {
                    ty: BufferBindingType::Storage { .. },
                    ..
                } => 2,
                BindingType::StorageTexture { .. } => 3,
                BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    ..
                } => 4,
                _ => panic!("{name} unexpected layout entry {entry:?}"),
            };
            counts[category] += entry.count.map_or(1, |n| n.get());
        }
        check_stage(&format!("{name}/{stage:?}"), counts);
    }
}

fn check_stage(label: &str, counts: [u32; 5]) {
    // Sampled textures, samplers, storage buffers, storage textures, uniform buffers.
    assert!(
        counts
            .into_iter()
            .zip([16, 16, 8, 4, 12])
            .all(|(used, max)| used <= max),
        "{label} stage counts {counts:?}"
    );
}

fn check(name: &str, source: &str) -> (usize, usize) {
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|e| panic!("{name} {}", e.emit_to_string(source)));
    let validated =
        valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::all())
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name} {}", e.emit_to_string(source)));
    // Include the union of vertex and fragment declarations, even when the
    // two stages use disjoint entries in a shared group. Compute entry points
    // have independent layouts and may reuse the same slots for other types.
    let mut raster_groups: [std::collections::BTreeSet<u32>; 4] = Default::default();
    let mut compute = 0;
    for (i, entry) in module.entry_points.iter().enumerate() {
        let label = format!("{name}/{}", entry.name);
        let info = validated.get_entry_point(i);
        let mut groups = [0u32; 4];
        let mut counts = [0u32; 5];
        for (handle, var) in module.global_variables.iter() {
            let Some(binding) = &var.binding else {
                continue;
            };
            if info[handle].is_empty() {
                continue;
            }
            let (ty, count) = match module.types[var.ty].inner {
                TypeInner::BindingArray {
                    base,
                    size: naga::ArraySize::Constant(n),
                } => (base, n.get()),
                _ => (var.ty, 1),
            };
            let category = match (var.space, &module.types[ty].inner) {
                (
                    AddressSpace::Handle,
                    TypeInner::Image {
                        class: ImageClass::Storage { .. },
                        ..
                    },
                ) => 3,
                (AddressSpace::Handle, TypeInner::Image { .. }) => 0,
                (AddressSpace::Handle, TypeInner::Sampler { .. }) => 1,
                (AddressSpace::Storage { .. }, _) => 2,
                (AddressSpace::Uniform, _) => 4,
                _ => panic!("{label} unexpected binding {binding:?}"),
            };
            counts[category] += count;
            groups[binding.group as usize] += count;
            if entry.stage != ShaderStage::Compute {
                raster_groups[binding.group as usize].insert(binding.binding);
            }
        }
        assert!(
            groups.iter().all(|&n| n <= 16),
            "{label} bindings per group {groups:?}"
        );
        check_stage(&label, counts);
        if entry.stage == ShaderStage::Compute {
            compute += 1;
            let [x, y, z] = entry.workgroup_size;
            assert!(
                x <= 256 && y <= 256 && z <= 64 && x * y * z <= 256,
                "{label} workgroup {x}x{y}x{z}"
            );
        }
    }
    for (group, slots) in raster_groups.iter().enumerate() {
        assert!(
            slots.len() <= 16,
            "{name} raster group {group} bindings {slots:?}"
        );
    }
    (compute, module.entry_points.len() - compute)
}

#[test]
fn webgpu_core_sprite_tile_mesh_skin_canvas_mask_and_back_buffer() {
    // BackBufferSprite2d replaces the group-zero main texture on the quad.
    for (name, source) in builtin::all_builtins() {
        if matches!(
            name,
            "GPU_PARTICLES_2D" | "SHADOW_FIELD_2D" | "TILED_LIGHTS_2D" | "LIGHTING_2D"
        ) {
            continue;
        }
        let hooked;
        let source = if name.ends_with("_MATERIAL") {
            hooked = format!(
                "{source}\nfn material_fragment(sampled:vec4f,tint:vec4f,uv:vec2f)->vec4f{{
                    return sampled*tint;
                }}"
            );
            &hooked
        } else {
            source
        };
        assert!(check(name, source).1 > 0, "{name}");
    }
}

#[test]
fn webgpu_core_tiled_lighting_and_shadow_field() {
    assert_eq!(check("tiled lights", builtin::TILED_LIGHTS_2D()).0, 1);
    assert_eq!(check("JFA", builtin::SHADOW_FIELD_2D()).0, 3);
    assert!(check("lighting", builtin::LIGHTING_2D()).1 > 0);
}

#[test]
fn webgpu_core_gpu_particle_compute_and_draw() {
    let (compute, draw) = check("particles", builtin::GPU_PARTICLES_2D());
    assert_eq!(compute, 3);
    assert!(draw >= 3);
}

#[test]
fn webgpu_core_combat_material_variants() {
    for binding in crate::material::combat_fx::samples() {
        let generation = binding.generation();
        let shader = generation.shader();
        for source in [
            shader.source(),
            shader.normal_shader_source(),
            shader.forward_shader_source(),
        ] {
            assert!(check(generation.declaration().id(), source).1 > 0);
        }
    }
}
