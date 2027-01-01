use super::*;

fn reflect(source: &str) -> Result<String, Box<dyn Error>> {
    let (module, _) = validate_wgsl("TEST", source, Capabilities::empty())?;
    let mut symbols = GeneratedSymbols::default();
    collect_workgroup_sizes(&mut symbols, "TEST", "compute.wesl", &module)?;
    Ok(symbols.emit())
}

#[test]
fn opt_in_emits_typed_constants_and_checks_only_compute_overrides() {
    let source = r"
        override gain: f32 = 1.0;
        @fragment fn fs() -> @location(0) vec4f { return vec4f(gain); }
        @group(0) @binding(2) var<storage, read_write> dst: f32;
        @compute @workgroup_size(4) fn run() { dst = 2.0; }
    ";
    let generate = |source: &str| -> Result<String, Box<dyn Error>> {
        let (module, info) = validate_wgsl("TEST", source, Capabilities::default())?;
        let mut symbols = GeneratedSymbols::default();
        collect_workgroup_sizes(&mut symbols, "TEST", "test", &module)?;
        collect_compute_reflections(&mut symbols, "TEST", "test", &module, &info, "::gpu")?;
        Ok(symbols.emit())
    };
    assert!(!reflect(source).unwrap().contains("REFLECTION"));
    let generated = generate(source).unwrap();
    assert!(generated.contains("TEST_RUN_REFLECTION: ::gpu::gpu::compute::TypedComputeEntry"));
    assert!(generated.contains("workgroup_size: TEST_RUN_WORKGROUP_SIZE"));
    assert!(
        generated
            .contains("::gpu::ComputeBindingKind::StorageBuffer { read_only: false, min_size: 4 }")
    );
    let handles = generate(
        r"
        @group(1) @binding(0) var tex: texture_depth_2d_array;
        @group(1) @binding(1) var cmp: sampler_comparison;
        @compute @workgroup_size(1) fn run(){ _=tex; _=cmp; }
    ",
    )
    .unwrap();
    assert!(handles.contains("group: 1, binding: 0, kind: ::gpu::shader::ComputeShaderBindingKind::SampledTexture { view: ::gpu::shader::ComputeShaderBindingKind::D2_ARRAY, sample: ::gpu::shader::ComputeShaderBindingKind::DEPTH, multisampled: false }"));
    assert!(handles.contains("group: 1, binding: 1, kind: ::gpu::shader::ComputeShaderBindingKind::Sampler { comparison: true }"));
    assert!(!generated.contains("TEST_FS_REFLECTION"));
    assert!(
        generate(&source.replace("dst = 2.0", "dst = gain"))
            .unwrap_err()
            .to_string()
            .contains("compute overrides")
    );
}

#[test]
fn names_constants_by_entry_and_reflects_evaluated_sizes() {
    const RASTER: &str = "@fragment fn fragment() -> @location(0) vec4f { return vec4f(1.0); }";
    assert!(reflect(RASTER).unwrap().is_empty());
    let single = format!("{RASTER}\nconst X = 4 * 2; @compute @workgroup_size(X, 3) fn run() {{}}");
    let output = reflect(&single).unwrap();
    assert!(output.contains("pub const TEST_RUN_WORKGROUP_SIZE: [u32; 3] = [8, 3, 1];"));

    let multi = format!("{single}\n@compute @workgroup_size(2, 3, 4) fn other_entry() {{}}");
    let output = reflect(&multi).unwrap();
    assert!(output.contains("pub const TEST_RUN_WORKGROUP_SIZE: [u32; 3] = [8, 3, 1];"));
    assert!(output.contains("pub const TEST_OTHER_ENTRY_WORKGROUP_SIZE: [u32; 3] = [2, 3, 4];"));
    assert!(!output.contains("TEST_WORKGROUP_SIZE"));
}

#[test]
fn rejects_overrides_and_colliding_uppercase_names() {
    let overridden = "override X: u32 = 4; @compute @workgroup_size(X) fn run() {}";
    assert!(
        reflect(overridden)
            .unwrap_err()
            .to_string()
            .contains("fixed @workgroup_size")
    );
    let colliding =
        "@compute @workgroup_size(4) fn run() {} @compute @workgroup_size(8) fn Run() {}";
    assert!(
        reflect(colliding)
            .unwrap_err()
            .to_string()
            .contains("symbol TEST_RUN_WORKGROUP_SIZE collides between compute entry run in compute.wesl and compute entry Run in compute.wesl")
    );
}

#[test]
fn generated_workgroups_share_the_shader_namespace_in_both_orders() {
    let (module, _) = validate_wgsl(
        "TEST",
        "@compute @workgroup_size(4) fn run() {}",
        Capabilities::empty(),
    )
    .unwrap();
    for shader_first in [false, true] {
        let mut symbols = GeneratedSymbols::default();
        let declare_shader = |symbols: &mut GeneratedSymbols| {
            symbols.insert(
                "TEST_RUN_WORKGROUP_SIZE".into(),
                "raster.wesl".into(),
                String::new(),
            )
        };
        let error = if shader_first {
            declare_shader(&mut symbols).unwrap();
            collect_workgroup_sizes(&mut symbols, "TEST", "compute.wesl", &module)
                .unwrap_err()
                .to_string()
        } else {
            collect_workgroup_sizes(&mut symbols, "TEST", "compute.wesl", &module).unwrap();
            declare_shader(&mut symbols).unwrap_err()
        };
        assert!(error.contains("symbol TEST_RUN_WORKGROUP_SIZE collides"));
        assert!(
            error.contains("compute entry run in compute.wesl") && error.contains("raster.wesl")
        );
    }
}

#[test]
fn ray_query_preserves_wesl_directive_and_validates_without_wgsl_round_trip() {
    let source = include_str!("ray_query.wesl");
    let root: ModulePath = "package::ray_query_probe".parse().unwrap();
    let mut resolver = VirtualResolver::new();
    resolver.add_module(root.clone(), source.into());
    let mut options = compiler_options();
    options.strip = true;
    options.mangler = ManglerKind::None;
    let compiled = wesl::compile(&root, &options, &resolver).unwrap();
    let wgsl = minify_wgsl(&lowering::emit(&compiled.syntax, |_, _, _| {}));
    assert!(wgsl.starts_with("enable wgpu_ray_query;"), "{wgsl}");
    for text in [source, &wgsl] {
        assert!(validate_wgsl("probe", text, BuiltinCapabilities::Default.into_naga()).is_err());
        let (module, _) =
            validate_wgsl("probe", text, BuiltinCapabilities::RayQuery.into_naga()).unwrap();
        assert!(
            module
                .types
                .iter()
                .any(|(_, ty)| matches!(ty.inner, naga::TypeInner::RayQuery { .. }))
        );
    }
}

#[test]
fn stock_diagnostics_are_bounded_and_identify_the_shader() {
    let source = format!(
        "fn main() {{ {} }}",
        "x".repeat(wgsl::MAX_DIAGNOSTIC_BYTES * 2)
    );
    let message = validate_wgsl("STOCK", &source, Capabilities::empty())
        .unwrap_err()
        .to_string();
    assert!(message.starts_with("STOCK: "));
    assert!(message.len() <= wgsl::MAX_DIAGNOSTIC_BYTES);
}

#[test]
fn module_segments_cannot_replace_the_mounted_root() {
    let resolver = MultiRootResolver::new([]);
    for segment in [
        "",
        ".",
        "..",
        "a/b",
        r"a\b",
        "C:drive",
        "stream:alias",
        "a\0b",
    ] {
        let mut path: ModulePath = "package::valid".parse().unwrap();
        path.components[0] = segment.into();
        assert!(
            matches!(resolver.fs_path(&path), Err(ResolveError::ModuleNotFound(_, reason)) if reason.contains("invalid shader module segment"))
        );
    }
}

#[test]
fn shader_mount_preserves_native_identity_and_uses_portable_diagnostics() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/unit");
    let resolver = MultiRootResolver::new([root.join("absent"), root.clone()]);
    let path = "package::ray_query".parse().unwrap();
    let file = root.join("ray_query.wesl").canonicalize().unwrap();
    assert_eq!(resolver.fs_path(&path).unwrap(), file);
    assert_eq!(
        resolver.resolve_source(&path).unwrap(),
        include_str!("ray_query.wesl")
    );
    #[cfg(windows)]
    let file = nara_core::vfs::strip_verbatim_prefix(&file);
    assert_eq!(
        resolver.display_name(&path).unwrap(),
        file.display().to_string()
    );
}

#[cfg(unix)]
#[test]
fn a_link_outside_the_first_mount_cannot_fall_through_to_another_mount() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/unit");
    struct Mount(PathBuf);
    impl Drop for Mount {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let id = nara_core::EntityUuid::try_random().unwrap();
    let path = std::env::temp_dir().join(format!("nara-shader-mount-{id}"));
    fs::create_dir(&path).unwrap();
    let mount = Mount(path);
    let file = mount.0.join("ray_query.wesl");
    std::os::unix::fs::symlink(root.join("ray_query.wesl"), &file).unwrap();
    let resolver = MultiRootResolver::new([mount.0.clone(), root]);
    let path = "package::ray_query".parse().unwrap();
    let result = resolver.resolve_source(&path);
    assert!(
        matches!(result, Err(ResolveError::ModuleNotFound(_, reason)) if reason.contains("escapes mounted root"))
    );
}
