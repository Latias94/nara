use nara_pbr_shader::binding_budget::{assert_webgpu_core, assert_webgpu_core_counts};
use wgpu::{BindingType, BufferBindingType, ShaderStages};

use super::{input_layout, ssr::ssr_layout_entries};

#[test]
fn webgpu_core_post_process_layouts() {
    for (name, source) in crate::builtin::all_builtins() {
        assert_webgpu_core(name, source, false);
    }
    let camera = assert_webgpu_core("camera", crate::builtin::CAMERA_POST(), false);
    for (name, counts) in [
        ("fs_ssr", [6, 0, 0, 0, 1]),
        ("fs_dof_prefilter", [2, 0, 0, 0, 1]),
        ("fs_dof_gather", [3, 1, 0, 0, 1]),
        ("fs_depth_of_field", [4, 1, 0, 0, 1]),
    ] {
        assert_eq!(
            camera
                .iter()
                .find(|(entry, _)| entry.ends_with(name))
                .unwrap()
                .1,
            counts,
            "{name}"
        );
    }
    let display = assert_webgpu_core(
        "stock color grading and other display effects",
        nara_post_process::shader::builtin::POST_EFFECTS,
        false,
    );
    assert_eq!(
        display
            .iter()
            .find(|(entry, _)| entry.ends_with("/fs_color_grading"))
            .unwrap()
            .1,
        [3, 1, 0, 0, 1],
    );
    let layouts = [
        (
            "TAA, motion blur and depth of field",
            input_layout(ShaderStages::FRAGMENT).to_vec(),
        ),
        ("SSR", ssr_layout_entries().to_vec()),
    ];
    let stylized = crate::stylized::PAINTERLY
        .iter()
        .chain(crate::stylized::INK_CREASE)
        .map(|stage| {
            (
                stage.fragment_entry,
                stage.layout_entries(crate::stylized::UNIFORM_SIZE),
            )
        });
    for (label, entries) in layouts.into_iter().chain(stylized) {
        for stage in [
            ShaderStages::VERTEX,
            ShaderStages::FRAGMENT,
            ShaderStages::COMPUTE,
        ] {
            let mut counts = [0; 5];
            for entry in entries
                .iter()
                .filter(|entry| entry.visibility.contains(stage))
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
                    other => panic!("{label}: unaccounted binding {other:?}"),
                };
                counts[category] += entry.count.map_or(1, |count| count.get());
            }
            assert_webgpu_core_counts(&format!("{label}/{stage:?}"), counts);
            eprintln!("{label}/{stage:?}: {counts:?}");
        }
    }
}

#[test]
fn webgpu_core_multi_pass_rejects_excess_texture_bindings() {
    use crate::{MultiPassEffect, MultiPassInput, MultiPassStage};

    const OVER_BUDGET: &[MultiPassStage] = &[MultiPassStage {
        fragment_entry: "fs_main",
        inputs: &[MultiPassInput::GraphRead(0, wgpu::TextureSampleType::Depth); 17],
        output: None,
    }];
    assert!(MultiPassEffect::new("over_budget", "", 16, &[], OVER_BUDGET).is_err());
}
