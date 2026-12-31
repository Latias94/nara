//! Screen-space contact shadows and camera-centered diffuse probe lighting.

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::Component;
use nara_render_3d::{Gpu3dPass, RenderFeature3dAppExt};
use nara_render_core::ViewPipelineId;

pub use ddgi::{DdgiRuntimeStatus, DdgiTracingBackend};
pub use sscs::{SscsRuntimeStatus, SscsTracingBackend};

pub use nara_render_data_3d::{
    AmbientCubeGrid3d, DdgiCascade3d, DdgiVolume3d, GiDirtyRegion3d, GiDirtyRegionShape3d,
    GiEmissiveProxy3d, GiEmissiveProxyShape3d, SscsSettings, SsilSettings,
};

pub mod prelude {
    pub use super::{
        AmbientCubeGrid3d, DdgiCascade3d, DdgiRuntimeStatus, DdgiTracingBackend, DdgiVolume3d,
        Gi3dPlugin, GiDebugViewMode, GiDirtyRegion3d, GiDirtyRegionShape3d, GiEmissiveProxy3d,
        GiEmissiveProxyShape3d, GiOriginExemption, SscsRuntimeStatus, SscsSettings,
        SscsTracingBackend, SsilSettings, install_gi_3d,
    };
}

const ID: PluginId = PluginId::new("nara.gi.3d");

/// Scene origin policy for ambient grids. Worlds using floating origins can insert
/// `GiOriginExemption(nara_scene::spatial::is_origin_exempt)` to include inherited
/// exemptions. Without a policy all authored grid bounds are absolute.
#[derive(Clone, Copy, nara_ecs::Resource)]
pub struct GiOriginExemption(pub fn(&nara_ecs::World, nara_ecs::Entity) -> bool);

/// Optional camera component. Diagnostics replace the screen-indirect RGB contribution
/// before material shading, preserving the visibility channel.
#[derive(Clone, Copy, Component, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum GiDebugViewMode {
    #[default]
    Off = 0,
    /// Blend red emissive proxies with green screen or hardware geometry contributions, using the stronger
    /// of probe screen coverage and direct bounce. Blue environment or amber fallback
    /// fills the remaining fraction.
    SourceAttribution = 1,
    /// Resolved probe irradiance without screen-space composition.
    ProbeIrradiance = 2,
    /// Show the residual fraction in amber where no environment covers it.
    FallbackOnly = 3,
}

impl GiDebugViewMode {
    fn flag(self) -> f32 {
        f32::from(self as u8)
    }
}

/// Installs the optional 3D global illumination compute features on the stock renderer.
#[derive(Debug, Default)]
pub struct Gi3dPlugin;

impl Plugin for Gi3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Render)
            .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
            .requires_plugins(&[nara_render_3d::RENDER_3D_CORE_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<DdgiRuntimeStatus>()?;
        #[cfg(not(target_family = "wasm"))]
        Gpu3dPass::install_rt_scene(app)?;
        app.init_resource::<SscsRuntimeStatus>()?;
        app.add_render_feature_3d(ViewPipelineId::RENDER_3D, sscs::ContactShadows::default())?;
        app.add_render_feature_3d(ViewPipelineId::RENDER_3D, ddgi::DiffuseProbes::default())?;
        app.add_render_feature_3d(ViewPipelineId::RENDER_3D, ddgi::DiffuseProbes::ambient())?;
        Ok(())
    }
}

/// Installs GI on a custom or offscreen 3D view pipeline.
/// Initialize [`DdgiRuntimeStatus`] and [`SscsRuntimeStatus`] in the rendering world for backend diagnostics.
pub fn install_gi_3d(pass: &mut Gpu3dPass) {
    pass.register_feature(sscs::ContactShadows::default());
    pass.register_feature(ddgi::DiffuseProbes::default());
    pass.register_feature(ddgi::DiffuseProbes::ambient());
}

mod ddgi;
mod screen;
mod sscs;
mod tracing;

mod shader {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

fn compute_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    label: &str,
    source: &str,
    entries: &[wgpu::BindGroupLayoutEntry],
) -> wgpu::ComputePipeline {
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries,
    });
    compute_pipeline_with_groups(device, cache, label, source, [&layout])
}

fn compute_pipeline_with_groups<const N: usize>(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    label: &str,
    source: &str,
    groups: [&wgpu::BindGroupLayout; N],
) -> wgpu::ComputePipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &groups.map(Some),
        immediate_size: 0,
    });
    nara_render_core::gpu::create_compute_pipeline(
        device,
        &wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: Some(&layout),
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache,
        },
    )
}

const fn compute_entry(binding: u32, ty: wgpu::BindingType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty,
        count: None,
    }
}

const fn uniform<T>() -> wgpu::BindingType {
    wgpu::BindingType::Buffer {
        ty: wgpu::BufferBindingType::Uniform,
        has_dynamic_offset: false,
        min_binding_size: wgpu::BufferSize::new(size_of::<T>() as u64),
    }
}

const fn sampled(sample_type: wgpu::TextureSampleType) -> wgpu::BindingType {
    wgpu::BindingType::Texture {
        sample_type,
        multisampled: false,
        view_dimension: wgpu::TextureViewDimension::D2,
    }
}

const fn storage(format: wgpu::TextureFormat) -> wgpu::BindingType {
    wgpu::BindingType::StorageTexture {
        access: wgpu::StorageTextureAccess::WriteOnly,
        format,
        view_dimension: wgpu::TextureViewDimension::D2,
    }
}

#[cfg(test)]
#[test]
fn webgpu_core_gi_binding_budget() {
    use nara_render_core::gpu::adapter_matrix::check;
    use nara_render_core::gpu::{PipelineTarget::Compute, ray_tracing::scene_layout_entries};
    check(Compute, &[&sscs::ENTRIES], (0, 1), "Restricted-1");
    check(
        Compute,
        &[&sscs::ENTRIES, &sscs::RT_ENTRIES],
        (0, 1),
        "Restricted-1",
    );
    check(Compute, &[&ddgi::UPDATE_ENTRIES], (1, 2), "Mali-like-3");
    check(
        Compute,
        &[&ddgi::UPDATE_ENTRIES, &scene_layout_entries()],
        (2, 2),
        "Mali-like-3",
    );
    check(Compute, &[&ddgi::RESOLVE_ENTRIES], (0, 1), "Restricted-1");
    let layouts = [
        (&sscs::ENTRIES[..], [1, 0, 0, 1, 1]),
        (&ddgi::UPDATE_ENTRIES[..], [5, 0, 1, 2, 1]),
        (&ddgi::RESOLVE_ENTRIES[..], [6, 1, 0, 1, 1]),
    ];
    let builtins = shader::all_builtins();
    #[cfg(not(target_family = "wasm"))]
    let builtins = {
        let mut builtins = builtins;
        // Acceleration structures have no WebGPU Core binding category. The build
        // validates the native variant with Naga's RAY_QUERY capability.
        let (name, rt) = builtins.pop().unwrap();
        assert_eq!(name, "DDGI_UPDATE_RT");
        assert!(rt.contains("wgpu_ray_query"));
        assert_eq!(shader::DDGI_UPDATE_RT_MAIN_WORKGROUP_SIZE, [64, 1, 1]);
        let (name, rt) = builtins.pop().unwrap();
        assert_eq!(name, "SSCS_RT");
        assert!(rt.contains("wgpu_ray_query"));
        assert_eq!(
            shader::SSCS_RT_MAIN_WORKGROUP_SIZE,
            shader::SSCS_MAIN_WORKGROUP_SIZE
        );
        builtins
    };
    assert_eq!(layouts.len(), builtins.len());
    for ((name, wgsl), (entries, expected)) in builtins.into_iter().zip(layouts) {
        nara_render_3d::assert_webgpu_core_layout(name, &[entries]);
        let mut layout = [0; 5];
        for entry in entries {
            use wgpu::{BindingType, BufferBindingType};

            assert_eq!(entry.visibility, wgpu::ShaderStages::COMPUTE, "{name}");
            assert_eq!(entry.count, None, "{name}");
            let index = match entry.ty {
                BindingType::Texture { .. } => 0,
                BindingType::Sampler(_) => 1,
                BindingType::Buffer {
                    ty: BufferBindingType::Storage { read_only: true },
                    ..
                } => 2,
                BindingType::StorageTexture { .. } => 3,
                BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    ..
                } => 4,
                _ => panic!("{name}: unexpected binding {entry:?}"),
            };
            layout[index] += 1;
        }
        let reflected = nara_pbr_shader::binding_budget::assert_webgpu_core(name, wgsl, false);
        assert_eq!(reflected.len(), 1);
        assert_eq!(layout, expected, "{name} layout");
        assert_eq!(reflected[0].1, expected, "{name} reflection");
        eprintln!("{name} {layout:?}");
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn sscs_rt_preserves_bindings_and_lowers_on_metal() {
    use wgpu::naga::{
        self, TypeInner,
        valid::{Capabilities, ValidationFlags, Validator},
    };
    let module = naga::front::wgsl::parse_str(crate::shader::SSCS_RT()).unwrap();
    let info = Validator::new(
        ValidationFlags::all(),
        Capabilities::default() | Capabilities::RAY_QUERY,
    )
    .validate(&module)
    .unwrap();
    assert_eq!(module.entry_points.len(), 1);
    let entry = &module.entry_points[0];
    assert_eq!(entry.workgroup_size, [8, 8, 1]);
    let mut slots = [0u32; 2];
    for (handle, var) in module.global_variables.iter() {
        let Some(binding) = var.binding else { continue };
        slots[binding.group as usize] |= 1 << binding.binding;
        if binding.group == 1 {
            assert!(!info.get_entry_point(0)[handle].is_empty());
            match binding.binding {
                0 => assert!(matches!(
                    module.types[var.ty].inner,
                    TypeInner::AccelerationStructure {
                        vertex_return: false
                    }
                )),
                _ => panic!("unexpected scene binding {binding:?}"),
            }
        }
    }
    assert_eq!(slots, [0x7, 0x1]);
    #[cfg(target_os = "macos")]
    {
        use naga::back::msl;
        let mut resources = msl::EntryPointResources {
            sizes_buffer: Some(3),
            ..Default::default()
        };
        for binding in module
            .global_variables
            .iter()
            .filter_map(|(_, var)| var.binding)
        {
            let mut target = msl::BindTarget::default();
            match (binding.group, binding.binding) {
                (0, 0) => target.buffer = Some(0),
                (1, slot) => target.buffer = Some(1 + slot as u8),
                (_, slot) => target.texture = Some(slot as u8),
            }
            resources.resources.insert(binding, target);
        }
        let options = msl::Options {
            lang_version: (3, 0),
            fake_missing_bindings: false,
            per_entry_point_map: [(entry.name.clone(), resources)].into(),
            ..Default::default()
        };
        let (_, result) = msl::write_string(&module, &info, &options, &Default::default()).unwrap();
        result.entry_point_names[0].as_ref().unwrap();
    }
}
