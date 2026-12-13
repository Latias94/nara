#[cfg(feature = "2d")]
mod camera_rig;
#[cfg(feature = "3d")]
mod camera_vcam_shake;
#[cfg(all(feature = "2d", feature = "3d"))]
mod viewport_input;
