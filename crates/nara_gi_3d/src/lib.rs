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

fn compute_pipeline(device: &wgpu::Device, label: &str, source: &str) -> wgpu::ComputePipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: None,
        module: &module,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    })
}

#[cfg(test)]
#[test]
fn webgpu_core_gi_binding_budget() {
    for &(name, wgsl) in shader::ALL_BUILTINS {
        for (entry, counts) in
            nara_pbr_shader::binding_budget::assert_webgpu_core(name, wgsl, false)
        {
            eprintln!("{entry} {counts:?}");
        }
    }
}
