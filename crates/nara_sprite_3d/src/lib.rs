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
    }
}

#[cfg(feature = "runtime")]
mod authored;
#[cfg(any(feature = "runtime", test))]
mod basis;
#[cfg(feature = "runtime")]
mod components;
#[cfg(feature = "runtime")]
pub use authored::*;
#[cfg(feature = "runtime")]
mod geometry;
#[cfg(feature = "runtime")]
pub use geometry::{Card as ResolvedSprite3dCard, Pose as Sprite3dCardPose};
#[cfg(feature = "runtime")]
mod simulation;
#[cfg(feature = "runtime")]
pub use components::*;
#[cfg(feature = "runtime")]
pub use simulation::{
    ResolvedSprite3dPick, SPRITE_3D_SIMULATION_PLUGIN_ID, Sprite3dSimulationPlugin,
};
#[cfg(feature = "wgpu")]
mod gpu;
#[cfg(feature = "wgpu")]
pub use gpu::{
    SPRITE_3D_RENDER_PLUGIN_ID, Sprite3dFeature, Sprite3dRenderPlugin, install_sprite_3d_features,
};

#[cfg(feature = "runtime")]
pub mod prelude {
    #[cfg(feature = "wgpu")]
    pub use crate::{Sprite3dRenderPlugin, install_sprite_3d_features};
    pub use crate::{Sprite3dSimulationPlugin, authored::*, components::*};
}

#[cfg(all(test, feature = "runtime"))]
mod tests;
