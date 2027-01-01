//! Camera selectors and shared validation for CLI and programmatic requests.
use nara_core::{EntityUuid, Vec2, Vec3};
#[derive(Clone, Copy, Debug)]
pub enum CameraOverride {
    ThreeD {
        eye: Vec3,
        target: Vec3,
        fov_deg: f32,
    },
    TwoD {
        center: Vec2,
        zoom: f32,
    },
}

#[derive(Clone, Debug)]
pub enum CameraTarget {
    Uuid(EntityUuid),
    Name(String),
    Override(CameraOverride),
}

impl CameraTarget {
    /// The normalized UTF-8 selector forwarded to the helper and returned in evidence.
    pub fn argument(&self) -> String {
        match self {
            Self::Uuid(id) => id.to_string(),
            Self::Name(name) => format!("name:{name}"),
            Self::Override(camera) => {
                let (dimension, spec) = camera_override_argument(*camera);
                format!("{dimension}:{spec}")
            }
        }
    }
}

pub(super) fn parse_camera_target(value: &str) -> Result<CameraTarget, String> {
    if let Some(spec) = value.strip_prefix("2d:") {
        return camera_2d(spec).map(CameraTarget::Override);
    }
    if let Some(spec) = value.strip_prefix("3d:") {
        return camera_3d(spec).map(CameraTarget::Override);
    }
    if let Some(name) = value.strip_prefix("name:") {
        validate_camera_name(name)?;
        return Ok(CameraTarget::Name(name.into()));
    }
    validate_camera_name(value)?;
    Ok(value
        .parse()
        .map_or_else(|_| CameraTarget::Name(value.into()), CameraTarget::Uuid))
}

pub(super) fn validate_camera_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("--camera name must not be empty".into());
    }
    Ok(())
}

// During option parsing the final viewport height may not yet be known.
pub(super) fn validate_camera_override(
    camera: CameraOverride,
    height: Option<u32>,
) -> Result<(), String> {
    match camera {
        CameraOverride::TwoD { center, zoom } => {
            if !center.is_finite() {
                return Err("--camera-2d requires finite x,y coordinates".into());
            }
            if !zoom.is_finite() || zoom <= 0.0 {
                return Err("--camera-2d zoom must be finite and positive".into());
            }
            if let Some(height) = height {
                viewport_height(height, zoom)?;
            }
        }
        CameraOverride::ThreeD {
            eye,
            target,
            fov_deg,
        } => {
            if !eye.is_finite() || !target.is_finite() {
                return Err("--camera-3d requires finite eye and target coordinates".into());
            }
            if eye == target {
                return Err("--camera-3d eye and target must be different".into());
            }
            let delta = target - eye;
            let separation = delta.length_squared();
            if !separation.is_finite() || separation <= 1.0e-12 || delta.try_normalize().is_none() {
                return Err("--camera-3d requires a representable view direction".into());
            }
            if !(1.0..=170.0).contains(&fov_deg) {
                return Err("--camera-3d fov_deg requires a number in 1..=170".into());
            }
        }
    }
    Ok(())
}

pub(super) fn camera_override_argument(camera: CameraOverride) -> (&'static str, String) {
    match camera {
        CameraOverride::ThreeD {
            eye,
            target,
            fov_deg,
        } => (
            "3d",
            format!(
                "{},{},{}:{},{},{}:{fov_deg}",
                eye.x, eye.y, eye.z, target.x, target.y, target.z
            ),
        ),
        CameraOverride::TwoD { center, zoom } => {
            ("2d", format!("{},{}:{zoom}", center.x, center.y))
        }
    }
}

pub fn viewport_height(height: u32, zoom: f32) -> Result<f32, String> {
    let viewport = height as f32 / zoom;
    if viewport.is_finite() && viewport > 0.0 {
        Ok(viewport)
    } else {
        Err("--camera-2d zoom must produce a finite positive viewport height".into())
    }
}

fn coordinates<const COUNT: usize>(input: &str) -> Option<[f32; COUNT]> {
    let mut result = [0.0; COUNT];
    let mut fields = input.split(',');
    for output in &mut result {
        *output = fields
            .next()?
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite())?;
    }
    fields.next().is_none().then_some(result)
}

pub(super) fn camera_2d(value: &str) -> Result<CameraOverride, String> {
    let (center, zoom) = value.split_once(':').unwrap_or((value, "1"));
    let center = coordinates(center).ok_or("--camera-2d requires finite x,y coordinates")?;
    let camera = CameraOverride::TwoD {
        center: Vec2::from_array(center),
        zoom: zoom
            .parse()
            .map_err(|_| "--camera-2d zoom must be finite and positive")?,
    };
    validate_camera_override(camera, None)?;
    Ok(camera)
}

pub(super) fn camera_3d(value: &str) -> Result<CameraOverride, String> {
    let (eye, aim) = value
        .split_once(':')
        .ok_or("--camera-3d requires eye:target[:fov_deg]")?;
    let (aim, fov) = aim.split_once(':').unwrap_or((aim, "60"));
    let eye = Vec3::from_array(
        coordinates(eye).ok_or("--camera-3d eye requires finite x,y,z coordinates")?,
    );
    let target = Vec3::from_array(
        coordinates(aim).ok_or("--camera-3d target requires finite x,y,z coordinates")?,
    );
    let camera = CameraOverride::ThreeD {
        eye,
        target,
        fov_deg: fov
            .parse()
            .map_err(|_| "--camera-3d fov_deg requires a number in 1..=170")?,
    };
    validate_camera_override(camera, None)?;
    Ok(camera)
}
