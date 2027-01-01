//! Unified camera direction, presentation effects and spatial constraints.
#![forbid(unsafe_code)]
#![cfg(any(feature = "runtime", feature = "schema-2d", feature = "schema-3d"))]

fn finite_nonnegative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[cfg(feature = "runtime")]
fn elapsed_step(delta: f64) -> f64 {
    if delta.is_finite() { delta.max(0.) } else { 0. }
}

macro_rules! collect_schemas {
    ($($component:ty),+;) => {{
        use nara_reflect::Schema as _;
        Ok(vec![$(<$component>::type_schema()?),+])
    }};
}

#[cfg(feature = "runtime")]
macro_rules! register_schemas {
    ($($component:ty),+; $app:expr, $plugin:expr) => {{
        $(nara_scene::register_builtin_scene_component::<$component>($app)
            .map_err(|error| nara_app::PluginError::SetupFailed {
                plugin: $plugin,
                message: error.to_string(),
            })?;)+
        Ok(())
    }};
}

#[cfg(feature = "runtime")]
mod blend;
pub mod confiner;
pub mod controls;
pub mod director;
#[cfg(feature = "runtime")]
mod effects;
pub mod follow;
#[cfg(feature = "runtime")]
mod input;
#[cfg(feature = "3d")]
mod occlusion;
#[cfg(feature = "3d")]
pub use occlusion::*;
pub mod optics;
mod schema_values;
pub mod shake;
pub mod volumes;

pub use confiner::*;
pub use controls::*;
pub use director::*;
pub use follow::*;
pub use optics::*;
pub use shake::*;
pub use volumes::*;
#[cfg(feature = "runtime")]
pub use {
    blend::{CameraBlendState, CameraBlendTransition, CameraTransition},
    input::CameraInputTarget,
    nara_render_data::{Camera, CameraPresentationPoses, CameraProjection},
    nara_render_frame::{PixelArtPreset2d, PixelArtRect2d, PixelArtViewport2d},
};

pub mod prelude {
    pub use crate::*;
}

macro_rules! shared {
    ($visit:ident $(, $arg:expr)*) => {
        $visit!(CameraBrain, VirtualCamera, CameraFollow, CameraFraming,
                CameraShake, CameraConfiner, AtmosphereVolume; $($arg),*)
    };
}

#[cfg(feature = "schema-3d")]
macro_rules! spatial {
    ($visit:ident $(, $arg:expr)*) => {
        $visit!(FlyCamera3d, OrbitCamera3d, SpringArm3d, CameraLens, TelephotoRig; $($arg),*)
    };
}

/// Shared component schemas appear once, including in dual-pipeline catalogs.
pub fn builtin_camera_rig_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    let schemas: Result<_, nara_reflect::ComponentCodecError> = shared!(collect_schemas);
    #[cfg(feature = "schema-3d")]
    {
        let mut schemas: Vec<_> = schemas?;
        let extra: Result<_, nara_reflect::ComponentCodecError> = spatial!(collect_schemas);
        schemas.extend(extra?);
        Ok(schemas)
    }
    #[cfg(not(feature = "schema-3d"))]
    schemas
}
#[cfg(feature = "runtime")]
fn register(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
    let result: Result<(), nara_app::PluginError> =
        shared!(register_schemas, app, CAMERA_RIG_PLUGIN_ID);
    result?;
    #[cfg(feature = "schema-3d")]
    return spatial!(register_schemas, app, CAMERA_RIG_PLUGIN_ID);
    #[cfg(not(feature = "schema-3d"))]
    Ok(())
}
#[cfg(feature = "runtime")]
fn projected_pose(global: &nara_scene::spatial::GlobalTransform) -> Option<nara_core::Affine2> {
    let (origin, x, y, _) = global.affine_2d_axes();
    (origin.is_finite()
        && x.is_finite()
        && y.is_finite()
        && x.as_dvec2().perp_dot(y.as_dvec2()) != 0.0)
        .then(|| nara_core::Affine2::from_cols(x, y, origin))
}

#[cfg(feature = "runtime")]
fn exact_step(time: nara_ecs::Res<nara_app::FixedTime>) -> bool {
    time.is_exact_frame()
}

#[cfg(all(
    test,
    feature = "runtime",
    feature = "schema-3d",
    any(feature = "3d", not(feature = "2d"))
))]
#[path = "../tests/unit/controls/tests.rs"]
mod controller_tests;
#[cfg(all(test, feature = "runtime"))]
#[path = "../tests/unit/pixel_art.rs"]
mod pixel_art_tests;
#[cfg(all(test, feature = "runtime"))]
#[path = "../tests/unit/unified.rs"]
mod unified;

#[cfg(feature = "runtime")]
fn exp_decay_weight(rate: f32, dt: f32) -> f32 {
    if !dt.is_finite() || dt <= 0.0 || rate.is_nan() || rate <= 0.0 {
        return 0.0;
    }
    if rate.is_infinite() {
        return 1.0;
    }
    (-(-rate * dt).exp_m1()).clamp(0.0, 1.0)
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn exponential_response_handles_degenerate_time_and_rate() {
    for dt in [0., -1., f32::NAN, f32::INFINITY] {
        for rate in [1., f32::INFINITY] {
            assert_eq!(exp_decay_weight(rate, dt), 0.);
        }
    }
    for rate in [0., -1., f32::NAN, f32::NEG_INFINITY] {
        assert_eq!(exp_decay_weight(rate, 0.016), 0.);
    }
    assert_eq!(exp_decay_weight(f32::INFINITY, 0.016), 1.);
    assert!(exp_decay_weight(1., 1e-9) > 0.);
}
