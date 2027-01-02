use naga::{
    ImageClass, TypeInner,
    back::{msl, pipeline_constants},
};
use nara_shader_build::wgsl::{parse_wgsl, validate_wgsl};

fn assert_msl(name: &str, source: &str) {
    let module = parse_wgsl(source).unwrap_or_else(|e| panic!("{name}: {e}"));
    // Inspect the original IR before specialization can remove an unused helper.
    // Naga 30's Metal writer expects storage images to come from global bindings.
    let helpers = module
        .functions
        .iter()
        .map(|(_, f)| (f.name.as_deref().unwrap_or("<unnamed>"), f));
    let entries = module
        .entry_points
        .iter()
        .map(|ep| (ep.name.as_str(), &ep.function));
    for (function, body) in helpers.chain(entries) {
        for (index, argument) in body.arguments.iter().enumerate() {
            assert!(
                !matches!(
                    module.types[argument.ty].inner,
                    TypeInner::Image {
                        class: ImageClass::Storage { .. },
                        ..
                    }
                ),
                "{name}: {function} argument {index} is a storage texture"
            );
        }
    }
    let info = validate_wgsl(&module, source).unwrap_or_else(|e| panic!("{name}: {e}"));
    let (module, info) =
        pipeline_constants::process_overrides(&module, &info, None, &Default::default())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut options = msl::Options {
        fake_missing_bindings: false,
        lang_version: (3, 0),
        ..Default::default()
    };
    // Assign dense test slots for the resources reachable from each stage. The
    // writer otherwise emits placeholders for missing bindings by default.
    for (index, entry) in module.entry_points.iter().enumerate() {
        let usage = info.get_entry_point(index);
        let mut bindings = msl::EntryPointResources::default();
        let (mut buffers, mut textures, mut samplers) = (0.., 0.., 0..);
        for (handle, global) in module.global_variables.iter() {
            let Some(binding) = global.binding else {
                continue;
            };
            if usage[handle].is_empty() {
                continue;
            }
            let mut target = msl::BindTarget::default();
            match module.types[global.ty].inner {
                TypeInner::Image { .. } => target.texture = textures.next(),
                TypeInner::Sampler { .. } => {
                    target.sampler = samplers.next().map(msl::BindSamplerTarget::Resource)
                }
                _ => target.buffer = buffers.next(),
            }
            target.mutable = usage[handle].contains(naga::valid::GlobalUse::WRITE);
            assert!(
                bindings.resources.insert(binding, target).is_none(),
                "{name}/{}",
                entry.name
            );
        }
        bindings.sizes_buffer = buffers.next();
        options
            .per_entry_point_map
            .insert(entry.name.clone(), bindings);
    }
    let (_, translation) = msl::write_string(&module, &info, &options, &Default::default())
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(!module.entry_points.is_empty(), "{name}");
    assert_eq!(
        translation.entry_point_names.len(),
        module.entry_points.len(),
        "{name}"
    );
    for (entry, result) in module
        .entry_points
        .iter()
        .zip(translation.entry_point_names)
    {
        result.unwrap_or_else(|e| panic!("{name}/{}: {e}", entry.name));
    }
}
