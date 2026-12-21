//! Camera controller settings and systems for root Camera3d entities.

mod fly;
#[cfg(feature = "3d")]
mod lens;
#[cfg(feature = "3d")]
mod orbit;
mod settings;
#[cfg(feature = "3d")]
mod shake;
mod shots;
#[cfg(feature = "3d")]
mod spring_arm;
#[cfg(feature = "3d")]
mod virtual_camera;

pub use fly::FlyCamera3d;
#[cfg(feature = "3d")]
pub use fly::FlyCameraCommand3d;
#[cfg(feature = "3d")]
pub use lens::{LensTrack3d, LensTracks, sync_lens_to_camera};
#[cfg(feature = "3d")]
pub use nara_render_data::CameraPresentationPoses3d;
#[cfg(feature = "3d")]
pub use orbit::OrbitCameraState3d;
#[cfg(feature = "3d")]
pub use runtime::{CAMERA_RIG_3D_PLUGIN_ID, CameraRig3dPlugin, CameraTarget3d};
pub use settings::{CameraLens3d, CameraShake3d, OrbitCamera3d, SpringArm3d, SpringArmSweep3d};
#[cfg(feature = "3d")]
pub use shake::CameraShake3dState;
#[cfg(feature = "3d")]
pub use shots::CameraShot3d;
pub use shots::{CameraBrain3d, VirtualCamera3d};
#[cfg(feature = "physics-3d")]
pub use spring_arm::SpringArmCollision3d;
#[cfg(feature = "3d")]
pub use spring_arm::SpringArmState3d;

macro_rules! visit_schemas {
    ($visit:ident $(, $args:expr)*) => {
        $visit!(FlyCamera3d, OrbitCamera3d, SpringArm3d, CameraShake3d, CameraBrain3d, VirtualCamera3d, CameraLens3d; $($args),*)
    };
}

pub(super) fn schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    visit_schemas!(collect_schemas)
}

#[cfg(feature = "3d")]
mod runtime;

#[cfg(all(test, feature = "3d"))]
#[path = "../tests/unit/rig3d/tests.rs"]
mod tests;
