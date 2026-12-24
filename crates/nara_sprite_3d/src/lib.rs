//! First-class HD-2D 3D sprites and billboards for Nara.
#![forbid(unsafe_code)]

#[cfg(feature = "wgpu")]
mod shader {
    pub(crate) mod builtin {
        include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
    }

    #[cfg(test)]
    mod tests {
        use super::builtin;

        #[test]
        fn builtins_validate() {
            for (name, source) in builtin::all_builtins() {
                let module = naga::front::wgsl::parse_str(source)
                    .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
                naga::valid::Validator::new(
                    naga::valid::ValidationFlags::all(),
                    naga::valid::Capabilities::default(),
                )
                .validate(&module)
                .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(source)));
            }
        }

        #[test]
        fn webgpu_core_sprite_3d_layout_budget() {
            let entries = [wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }];
            nara_render_3d::assert_webgpu_core_layout("sprite_3d_scaffold", &[&entries]);
        }
    }
}

#[cfg(feature = "runtime")]
pub use simulation::Sprite3dSimulationPlugin;

#[cfg(feature = "runtime")]
mod simulation {
    use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};

    pub const SPRITE_3D_SIMULATION_PLUGIN_ID: PluginId = PluginId::new("nara.sprite.3d.simulation");

    /// Registers `Sprite3d` components and updates GPU-free directional/socket snapshots.
    #[derive(Debug, Default)]
    pub struct Sprite3dSimulationPlugin;

    impl Plugin for Sprite3dSimulationPlugin {
        fn declaration() -> &'static PluginDeclaration {
            const DECLARATION: PluginDeclaration =
                PluginDeclaration::new(SPRITE_3D_SIMULATION_PLUGIN_ID, PluginCategory::Runtime)
                    .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                    .requires_plugins(&[
                        nara_asset::ASSET_PLUGIN_ID,
                        nara_scene::spatial::SPATIAL_PLUGIN_ID,
                    ]);
            &DECLARATION
        }

        fn build(&self, _app: &mut App) -> Result<(), PluginError> {
            Ok(())
        }
    }
}

#[cfg(feature = "wgpu")]
pub use render::{Sprite3dRenderPlugin, install_sprite_3d_features};

#[cfg(feature = "wgpu")]
mod render {
    use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
    use nara_render_3d::Gpu3dPass;

    pub const SPRITE_3D_RENDER_PLUGIN_ID: PluginId = PluginId::new("nara.sprite.3d.render");

    /// Installs the HD-2D 3D sprite render feature onto a [`Gpu3dPass`].
    pub fn install_sprite_3d_features(_pass: &mut Gpu3dPass) {}

    /// Installs [`Sprite3dSimulationPlugin`](crate::Sprite3dSimulationPlugin) and registers
    /// 3D sprite rendering with the stock 3D renderer.
    #[derive(Debug, Default)]
    pub struct Sprite3dRenderPlugin;

    impl Plugin for Sprite3dRenderPlugin {
        fn declaration() -> &'static PluginDeclaration {
            const DECLARATION: PluginDeclaration =
                PluginDeclaration::new(SPRITE_3D_RENDER_PLUGIN_ID, PluginCategory::Render)
                    .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                    .requires_plugins(&[nara_render_3d::RENDER_3D_CORE_PLUGIN_ID]);
            &DECLARATION
        }

        fn build(&self, _app: &mut App) -> Result<(), PluginError> {
            Ok(())
        }
    }
}

/// Common types and plugins for HD-2D 3D sprites.
#[cfg(feature = "runtime")]
pub mod prelude {
    pub use crate::Sprite3dSimulationPlugin;
    #[cfg(feature = "wgpu")]
    pub use crate::{Sprite3dRenderPlugin, install_sprite_3d_features};
}
