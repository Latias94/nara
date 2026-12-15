//! Point and pointer picking through 2D and 3D scene views.

#[cfg(any(feature = "2d", feature = "3d"))]
mod focus;

#[cfg(feature = "2d")]
pub mod picking2d;
#[cfg(feature = "3d")]
pub mod picking3d;
#[cfg(feature = "2d")]
pub use picking2d::{
    Pickable2d, PointerPickEvent2d, RAY_PICK_2D_PLUGIN_ID, RayPick2d, RayPick2dPlugin,
    RayPickHit2d, pick_2d, pick_mesh_2d, pick_mesh_pointer_2d,
};
#[cfg(feature = "3d")]
pub use picking3d::{
    PickPointer3d, Pickable3d, PointerPick3d, PointerPickEvent3d, RayPick3d, RayPick3dPlugin,
    RayPickHit3d, RayPickQuery3d,
};

/// Installs the enabled dimensions' picking plugins. Install `nara_input::InputPlugin` in the
/// app or the same plugin batch.
#[cfg(any(feature = "2d", feature = "3d"))]
#[derive(Clone, Copy, Debug, Default)]
pub struct PickingPlugin;

#[cfg(any(feature = "2d", feature = "3d"))]
impl nara_app::PluginGroup for PickingPlugin {
    fn build(self) -> nara_app::PluginGroupBuilder {
        let plugins = nara_app::PluginGroupBuilder::new();
        #[cfg(feature = "2d")]
        let plugins = plugins.add(RayPick2dPlugin);
        #[cfg(feature = "3d")]
        let plugins = plugins.add(RayPick3dPlugin);
        plugins
    }
}

/// World and pointer queries, hit types, and plugins for the enabled picking dimensions.
pub mod prelude {
    #[cfg(any(feature = "2d", feature = "3d"))]
    pub use crate::PickingPlugin;
    #[cfg(feature = "3d")]
    pub use crate::{
        PickPointer3d, Pickable3d, PointerPick3d, PointerPickEvent3d, RayPick3d, RayPick3dPlugin,
        RayPickHit3d, RayPickQuery3d,
    };
    #[cfg(feature = "2d")]
    pub use crate::{
        Pickable2d, PointerPickEvent2d, RAY_PICK_2D_PLUGIN_ID, RayPick2d, RayPick2dPlugin,
        RayPickHit2d, pick_2d, pick_mesh_2d, pick_mesh_pointer_2d,
    };
}

#[cfg(all(test, any(feature = "2d", feature = "3d")))]
mod tests {
    use super::prelude::*;
    use nara_app::{App, Plugin};
    use nara_input::InputPlugin;

    #[test]
    fn picking_group_installs_the_enabled_dimensions() {
        let mut app = App::new();
        app.add_plugins((PickingPlugin, InputPlugin)).unwrap();
        #[cfg(feature = "2d")]
        assert!(app.has_plugin(RayPick2dPlugin::declaration().id));
        #[cfg(feature = "3d")]
        assert!(app.has_plugin(RayPick3dPlugin::declaration().id));
    }
}
