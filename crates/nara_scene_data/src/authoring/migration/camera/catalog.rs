//! Private wire descriptors, never installed as ECS components.
use super::*;
use crate::Easing;
use nara_core::{Color, Vec2, Vec3};
#[derive(SchemaValue)]
pub(super) enum OldProjection {
    #[schema(discriminant = 0)]
    Perspective {
        fov_y: f32,
        near: f32,
        far: Option<f32>,
    },
    #[schema(discriminant = 1)]
    Orthographic {
        viewport_height: f32,
        near: f32,
        far: f32,
    },
}
#[derive(SchemaValue)]
pub(super) enum ProjectionValue {
    #[schema(discriminant = 0)]
    Perspective {
        fov_y: f32,
        near: f32,
        far: Option<f32>,
    },
    #[schema(discriminant = 1)]
    Orthographic {
        height: f32,
        zoom: f32,
        near: f32,
        far: f32,
    },
}
#[derive(SchemaValue)]
pub(super) enum BoundsValue {
    #[schema(discriminant = 0)]
    Rect { min: Vec2, max: Vec2 },
}
macro_rules! descriptor {
    ($ty:ident, $id:literal, { $($field:ident: $kind:ty = $val:expr),* $(,)? }) => {
        #[derive(Schema)]
        #[schema(crate = "nara_reflect", id = $id, version = 1, default)]
        pub(super) struct $ty { $(pub(super) $field: $kind),* }
        impl Default for $ty {
            fn default() -> Self { Self { $($field: $val),* } }
        }
    };
}
descriptor!(Planar, "nara.Camera2dSource", {
    viewport_height: f32 = 720.,
    clear_color: Option<Color> = None,
    order: i32 = 0,
    active: bool = true,
});
descriptor!(Spatial, "nara.Camera3dSource", {
    enabled: bool = true,
    order: i32 = 0,
    clear_color: Option<Color> = None,
    aspect_ratio: Option<f32> = None,
    msaa_4x: bool = false,
});
descriptor!(Projection, "nara.Projection3dSource", {
    orthographic_height: Option<f32> = None,
    fov_y: f32 = std::f32::consts::FRAC_PI_3,
    near: f32 = 0.1,
    far: Option<f32> = None,
});
descriptor!(FlatBrain, "nara.CameraBrain2d", {
    channel: u32 = 0,
    default_blend_duration: f32 = 0.25,
    default_blend_easing: Easing = Easing::Linear,
});
descriptor!(PbrBrain, "nara.CameraBrain3d", {
    channel: u32 = 0,
    default_blend_duration: f32 = 0.25,
    default_blend_easing: Easing = Easing::Linear,
});
descriptor!(FlatShot, "nara.VirtualCamera2d", {
    priority: i32 = 0,
    enabled: bool = true,
    channel: u32 = 0,
    viewport_height: Option<f32> = None,
    zoom: Option<f32> = None,
    blend_duration: f32 = 0.,
    blend_easing: Easing = Easing::Linear,
});
descriptor!(PbrShot, "nara.VirtualCamera3d", {
    priority: i32 = 0,
    enabled: bool = true,
    channel: u32 = 0,
    projection: Option<OldProjection> = None,
    blend_duration: f32 = 0.,
    blend_easing: Easing = Easing::Linear,
});
descriptor!(Follow, "nara.CameraRig2d", {
    target: Option<EntityUuid> = None,
    deadzone: Vec2 = Vec2::ZERO,
    smooth_time: f32 = 0.,
    pixel_snap: Option<f32> = None,
    look_ahead: Vec2 = Vec2::ZERO,
    look_ahead_smooth_time: f32 = 0.,
    look_ahead_speed_threshold: f32 = 0.,
});
descriptor!(Framing, "nara.CameraFraming2d", {
    targets: Vec<EntityUuid> = Vec::new(),
    margin: Vec2 = Vec2::splat(16.),
    min_zoom: f32 = 0.25,
    max_zoom: f32 = 4.,
});
descriptor!(Bounds, "nara.CameraBounds2d", {
    min: Vec2 = Vec2::ZERO,
    max: Vec2 = Vec2::ZERO,
});
descriptor!(FlatShake, "nara.CameraShake2d", {
    initial_trauma: f32 = 0.,
    decay: f32 = 1.5,
    max_translation: Vec2 = Vec2::splat(6.),
    max_rotation: f32 = 0.03,
    frequency: f32 = 1.,
    seed: u32 = 0,
});
descriptor!(PbrShake, "nara.CameraShake3d", {
    initial_trauma: f32 = 0.,
    decay: f32 = 1.5,
    max_translation: Vec3 = Vec3::splat(0.1),
    max_rotation: Vec3 = Vec3::splat(0.03),
    frequency: f32 = 10.,
    seed: u32 = 0,
});
descriptor!(Lens, "nara.CameraLens3d", {
    focal_length_mm: f32 = 35.,
    sensor_height_mm: f32 = 24.,
    f_stop: f32 = 4.,
    focus_distance: f32 = 12.,
});
pub(super) fn legacy() -> Result<Vec<ComponentSchema>, ComponentCodecError> {
    Ok(vec![
        Planar::type_schema()?,
        Spatial::type_schema()?,
        Projection::type_schema()?,
        FlatBrain::type_schema()?,
        PbrBrain::type_schema()?,
        FlatShot::type_schema()?,
        PbrShot::type_schema()?,
        Follow::type_schema()?,
        Framing::type_schema()?,
        Bounds::type_schema()?,
        FlatShake::type_schema()?,
        PbrShake::type_schema()?,
        Lens::type_schema()?,
    ])
}
pub(super) const IDS: [(&str, &str); 15] = [
    ("nara.Camera2dSource", "nara.Camera"),
    ("nara.Camera3dSource", "nara.Camera"),
    ("nara.Projection3dSource", "nara.Camera"),
    ("nara.Camera2d", "nara.Camera"),
    ("nara.Camera3d", "nara.Camera"),
    ("nara.CameraBrain2d", "nara.CameraBrain"),
    ("nara.CameraBrain3d", "nara.CameraBrain"),
    ("nara.VirtualCamera2d", "nara.VirtualCamera"),
    ("nara.VirtualCamera3d", "nara.VirtualCamera"),
    ("nara.CameraRig2d", "nara.CameraFollow"),
    ("nara.CameraFraming2d", "nara.CameraFraming"),
    ("nara.CameraBounds2d", "nara.CameraConfiner"),
    ("nara.CameraShake2d", "nara.CameraShake"),
    ("nara.CameraShake3d", "nara.CameraShake"),
    ("nara.CameraLens3d", "nara.CameraLens"),
];
