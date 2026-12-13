//! Screen-space contact shadows and camera-centered diffuse probe lighting.

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_render_3d::{Gpu3dPass, RenderFeature3dAppExt};
use nara_render_core::ViewPipelineId;

pub use nara_render_data::{
    AmbientCubeGrid3d, DdgiCascade3d, DdgiVolume3d, SscsSettings, SsilSettings,
};

const ID: PluginId = PluginId::new("nara.gi.3d");

/// Installs the optional 3D global illumination compute features on the stock renderer.
#[derive(Debug, Default)]
pub struct Gi3dPlugin;

impl Plugin for Gi3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Render)
            .requires_plugins(&[nara_render_3d::RENDER_3D_CORE_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.add_render_feature_3d(ViewPipelineId::RENDER_3D, sscs::ContactShadows::default())?;
        app.add_render_feature_3d(ViewPipelineId::RENDER_3D, ddgi::DiffuseProbes::default())?;
        Ok(())
    }
}

/// Installs GI on a custom or offscreen 3D view pipeline.
pub fn install_gi_3d(pass: &mut Gpu3dPass) {
    pass.register_feature(sscs::ContactShadows::default());
    pass.register_feature(ddgi::DiffuseProbes::default());
}

mod ddgi;
mod screen;
mod sscs;

mod shader {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

fn compute_pipeline(
    device: &wgpu::Device,
    label: &str,
    source: &str,
    entries: &[wgpu::BindGroupLayoutEntry],
) -> wgpu::ComputePipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let group = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries,
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(&group)],
        immediate_size: 0,
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(&layout),
        module: &module,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    })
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
    for (name, entries) in [
        ("SSCS", &sscs::ENTRIES[..]),
        ("DDGI update", &ddgi::UPDATE_ENTRIES[..]),
        ("DDGI resolve", &ddgi::RESOLVE_ENTRIES[..]),
    ] {
        nara_render_3d::assert_webgpu_core_layout(name, &[entries]);
    }
    for &(name, wgsl) in shader::ALL_BUILTINS {
        for (entry, counts) in
            nara_pbr_shader::binding_budget::assert_webgpu_core(name, wgsl, false)
        {
            eprintln!("{entry} {counts:?}");
        }
    }
}
