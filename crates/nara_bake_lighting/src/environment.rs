use std::{
    f32::consts::{PI, TAU},
    sync::Arc,
};

use nara_asset::{
    AssetProductRef,
    image::{AddressMode, ImageAsset, SamplerDescriptor},
};
use nara_core::{EntityUuid, Vec2, Vec3};
use nara_render_data::{Camera, RenderLayers};
use nara_render_data_3d::{AtmosphericSky3d, EnvironmentSettings3d, ProceduralSky};
use nara_scene::{
    authoring::SceneEntity,
    components::{CameraSource, EnvironmentMapSource, SkyboxSource},
};
use serde::Serialize;

use super::{
    BakeError,
    input::Products,
    light::scaled_radiance,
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
        let camera = row
            .typed::<CameraSource>()?
            .map(|source| Camera::from_source(&source, Some(layers)))
            .transpose()
            .map_err(super::invalid)?;
        let layers = camera.map_or(layers, |c| c.render_layers);
        if layers.is_empty()
            || camera.is_some_and(|camera| !camera.enabled || camera.pbr().is_none())
        {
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
                    .map(|color| scaled_radiance(rgb(color), settings.intensity)),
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
        let matches = |view: &&View| layers.intersects(view.layers);
        let mut views = self.cameras.iter().filter(matches);
        if views.clone().next().is_none() {
            views = self.standalone.iter().filter(matches);
        }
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
            Source::Image(reference, settings) => match products.environment_image(reference) {
                Ok(image) => Environment::Panorama(image, settings),
                Err(error @ (BakeError::Archive(_) | BakeError::Interrupted)) => return Err(error),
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
                scaled_radiance(sample(image, uv, sampler).truncate(), settings.intensity)
            }
        }
    }
}

#[test]
fn only_enabled_pbr_views_contribute_and_explicit_masks_win() {
    let mut views = Views::default();
    let mut row = SceneEntity::new(
        "0513a100-1111-7000-8000-000000000006".parse().unwrap(),
        "Camera",
    );
    row.set(&ProceduralSky::default()).unwrap();
    views.add(&row, RenderLayers::DEFAULT).unwrap();
    for source in [
        CameraSource::flat_2d(),
        CameraSource {
            enabled: false,
            ..CameraSource::pbr_3d()
        },
        CameraSource {
            render_layers: Some(4),
            ..CameraSource::pbr_3d()
        },
    ] {
        row.set(&source).unwrap();
        views.add(&row, RenderLayers::DEFAULT).unwrap();
    }
    assert_eq!(views.standalone.len(), 1);
    assert_eq!(views.cameras.len(), 1);
    assert_eq!(views.cameras[0].layers.bits(), 4);

    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("assets")).unwrap();
    std::fs::write(
        project.path().join("nara.toml"),
        "[project]\nname='Sky'\nversion='0.1.0'\n",
    )
    .unwrap();
    let index = super::Inspection::open(project.path()).unwrap();
    let mut products = Products::new(&index, project.path(), &|| false);
    let mut warnings = Vec::new();
    let sky = views
        .resolve(RenderLayers::DEFAULT, &mut products, &mut warnings)
        .unwrap();
    assert!(sky.sample(Vec3::Y).length_squared() > 0.0);
    assert!(sky.replaces_diffuse_ibl());
    assert!(warnings.is_empty());
}

#[test]
fn nonfinite_panorama_intensity_cannot_poison_black_channels() {
    use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};
    let image = Arc::new(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255, 0, 0, 255],
        )
        .unwrap(),
    );
    for intensity in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let sky = Environment::Panorama(
            image.clone(),
            EnvironmentSettings3d {
                intensity,
                ..Default::default()
            },
        );
        assert_eq!(sky.sample(Vec3::Y), Vec3::ZERO);
    }
}
