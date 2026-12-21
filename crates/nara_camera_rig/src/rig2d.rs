//! Orthographic tracking, framing, shake, and virtual shots.

mod pixel_art;
mod settings;
mod shots;
#[cfg(feature = "2d")]
mod tracking;
#[cfg(feature = "2d")]
mod virtual_camera;

pub use pixel_art::{PixelArtPreset2d, PixelArtRect2d, PixelArtViewport2d};
#[cfg(feature = "2d")]
pub use runtime::{CAMERA_RIG_2D_PLUGIN_ID, CameraRig2dPlugin};
pub use settings::{CameraBounds2d, CameraFraming2d, CameraRig2d, CameraShake2d};
pub use shots::{CameraBrain2d, VirtualCamera2d};
#[cfg(feature = "2d")]
pub(crate) use tracking::FramingOrigin2d;
#[cfg(feature = "2d")]
pub use tracking::{CameraShake2dState, CameraTarget2d, CameraTargetGroup2d, CameraTracking2d};

macro_rules! visit_schemas {
    ($visit:ident $(, $args:expr)*) => {
        $visit!(CameraBounds2d, CameraFraming2d, CameraRig2d, CameraShake2d, CameraBrain2d, VirtualCamera2d; $($args),*)
    };
}

pub(super) fn schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    visit_schemas!(collect_schemas)
}

#[cfg(feature = "2d")]
mod runtime;
