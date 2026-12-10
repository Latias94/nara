use std::{
    f32::consts::{PI, TAU},
    sync::Arc,
};

use nara_asset::{
    AssetProductRef,
    image::{AddressMode, ImageAsset, SamplerDescriptor},
};
use nara_core::{EntityUuid, Vec2, Vec3};
use nara_render_data::{AtmosphericSky3d, EnvironmentSettings3d, ProceduralSky, RenderLayers};
use nara_scene::{
    authoring::SceneEntity,
    components::{Camera3dSource, EnvironmentMapSource, SkyboxSource},
};
use serde::Serialize;

use super::{
    BakeError,
    input::Products,
    texture::{rgb, sample},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnbakedEnvironment {
    pub entity: EntityUuid,
    pub image: Option<AssetProductRef>,
    pub reason: String,
}

#[derive(PartialEq)]
enum Source {
    None,
    Gradient([Vec3; 3]),
    Image(AssetProductRef, EnvironmentSettings3d),
    Atmosphere,
}

struct View {
    entity: EntityUuid,
    layers: RenderLayers,
    source: Source,
}

#[derive(Default)]
pub(super) struct Views {
    cameras: Vec<View>,
    standalone: Vec<View>,
}

impl Views {
    pub(super) fn add(&mut self, row: &SceneEntity, layers: RenderLayers) -> Result<(), BakeError> {
        let camera = row.typed::<Camera3dSource>()?;
        if camera.is_some_and(|camera| !camera.enabled) {
            return Ok(());
        }
        let skybox = row.typed::<SkyboxSource>()?;
        let image = row
            .typed::<EnvironmentMapSource>()?
            .map(|source| source.image)
            .or_else(|| skybox.and_then(|sky| sky.image));
        let sky = row.typed::<ProceduralSky>()?.or_else(|| {
            skybox.filter(|sky| sky.gradient).map(|sky| ProceduralSky {
                ground: sky.ground,
                horizon: sky.horizon,
                zenith: sky.zenith,
            })
        });
        let source = if row.typed::<AtmosphericSky3d>()?.is_some() {
            Source::Atmosphere
        } else if let Some(image) = image {
            Source::Image(image, row.typed()?.unwrap_or_default())
        } else if let Some(sky) = sky {
            let settings = row.typed::<EnvironmentSettings3d>()?.unwrap_or_default();
            Source::Gradient(
                [sky.ground, sky.horizon, sky.zenith]
                    .map(|color| rgb(color) * settings.intensity.max(0.0)),
            )
        } else {
            Source::None
        };
        let view = View {
            entity: row.id,
            layers,
            source,
        };
        if camera.is_some() {
            self.cameras.push(view);
        } else if view.source != Source::None {
            self.standalone.push(view);
        }
        Ok(())
    }

    pub(super) fn resolve(
        &self,
        layers: RenderLayers,
        products: &mut Products<'_>,
        warnings: &mut Vec<UnbakedEnvironment>,
    ) -> Result<Environment, BakeError> {
        let views = if self.cameras.is_empty() {
            &self.standalone
        } else {
            &self.cameras
        };
        let mut views = views.iter().filter(|view| layers.intersects(view.layers));
        let Some(first) = views.next() else {
            return Ok(Environment::default());
        };
        if views.clone().any(|view| view.source != first.source) {
            for view in std::iter::once(first).chain(views) {
                if view.source != Source::None {
                    view.warn(
                        warnings,
                        "matching views have different environments".into(),
                    );
                }
            }
            return Ok(Environment::Runtime);
        }
        Ok(match first.source {
            Source::None => Environment::default(),
            Source::Gradient(colors) => Environment::Gradient(colors),
            Source::Atmosphere => {
                for view in std::iter::once(first).chain(views) {
                    view.warn(warnings, "atmospheric sky requires runtime IBL".into());
                }
                Environment::Runtime
            }
            Source::Image(reference, settings) => match products.image(reference) {
                Ok(image) => Environment::Panorama(image, settings),
                Err(error @ BakeError::Archive(_)) => return Err(error),
                Err(error) => {
                    let reason = error.to_string();
                    for view in std::iter::once(first).chain(views) {
                        view.warn(warnings, reason.clone());
                    }
                    Environment::Runtime
                }
            },
        })
    }
}

impl View {
    fn warn(&self, warnings: &mut Vec<UnbakedEnvironment>, reason: String) {
        let warning = UnbakedEnvironment {
            entity: self.entity,
            image: match self.source {
                Source::Image(reference, _) => Some(reference),
                _ => None,
            },
            reason,
        };
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
}

#[derive(Clone, Default)]
pub(super) enum Environment {
    #[default]
    None,
    Gradient([Vec3; 3]),
    Panorama(Arc<ImageAsset>, EnvironmentSettings3d),
    Runtime,
}

impl Environment {
    pub(super) fn replaces_diffuse_ibl(&self) -> bool {
        !matches!(self, Self::Runtime)
    }

    pub(super) fn sample(&self, mut direction: Vec3) -> Vec3 {
        match self {
            Self::None | Self::Runtime => Vec3::ZERO,
            Self::Gradient([ground, horizon, zenith]) => horizon.lerp(
                if direction.y >= 0.0 { *zenith } else { *ground },
                direction.y.abs(),
            ),
            Self::Panorama(image, settings) => {
                if settings.rotation_y.is_finite() {
                    let (sin, cos) = settings.rotation_y.sin_cos();
                    direction = Vec3::new(
                        cos * direction.x - sin * direction.z,
                        direction.y,
                        sin * direction.x + cos * direction.z,
                    );
                }
                let uv = Vec2::new(
                    direction.z.atan2(direction.x) / TAU + 0.5,
                    direction.y.clamp(-1.0, 1.0).acos() / PI,
                );
                let sampler = SamplerDescriptor {
                    address_mode_u: AddressMode::Repeat,
                    ..SamplerDescriptor::LINEAR_CLAMP
                };
                sample(image, uv, sampler).truncate() * settings.intensity.max(0.0)
            }
        }
    }
}
