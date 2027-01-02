use Policy::{CoarseLighting, FineGrained, SelectiveLighting};
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_pbr_shader::PsoManifest;
use nara_render_3d::{
    AreaLight3d, DirectionalLight, EnvironmentMap, Fog3d, FogMode3d, IrradianceProbe3d,
    IrradianceSh3d, LightCookie3d, Lightmap3d, LightmapAtlas3d, LightmapUvSet,
    PbrSpecialization as Spec, PbrSpecializationPolicy as Policy, PointLight, ReflectionProbe3d,
    ShadowConfig3d, ShadowFilterMode,
};
use nara_render_core::ViewPipelineId;

fn pass(renderer: &mut Renderer) -> &mut Gpu3dPass {
    renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
        .unwrap()
}

fn selective() -> Policy {
    SelectiveLighting(
        Spec::FOG
            .with(Spec::COOKIES, true)
            .with(Spec::AREA_LIGHTS, true),
    )
}

fn camera(world: &mut World) -> Entity {
    let mut camera = Camera::pbr_3d();
    camera.pbr_mut().unwrap().msaa = MsaaSamples::Off;
    world.spawn((camera, HdrSettings::linear())).id()
}

fn scene() -> (World, Entity, Entity) {
    let mut world = scene_world();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 128,
        local_shadow_resolution: 128,
        local_shadow_budget: 6,
        shadow_distance: 8.0,
        ..Default::default()
    });
    let eye = camera(&mut world);
    let receiver = spawn_quad(
        &mut world,
        Vec2::splat(0.94),
        Vec3::NEG_Z * 3.,
        material(Material3dDescriptor::default()),
    );
    (world, eye, receiver)
}

fn material(desc: Material3dDescriptor) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(Material3dAsset::new(desc).unwrap()))
}

fn sun(world: &mut World, shadows: bool) -> Entity {
    world
        .spawn((
            DirectionalLight {
                shadows_enabled: shadows,
                ..Default::default()
            },
            Transform {
                rotation: Quat::from_rotation_y(0.45),
                ..Default::default()
            },
        ))
        .id()
}

fn cookie() -> LightCookie3d {
    LightCookie3d::from_image(
        ImageAsset::new(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            [
                [255, 30, 0, 255],
                [40, 255, 20, 255],
                [20, 60, 230, 255],
                [255; 4],
            ]
            .concat(),
        )
        .unwrap(),
    )
}

fn probe() -> ReflectionProbe3d {
    let sky =
        EnvironmentMap::try_cubemap(1, std::array::from_fn(|_| vec![[0.2, 0.4, 0.1]])).unwrap();
    ReflectionProbe3d::new(sky, Vec3::splat(5.0))
}

fn toggle(world: &mut World, eye: Entity, bit: Spec) {
    let pose = Transform::from_xyz(0.3, 0., -1.);
    match bit {
        Spec::AREA_LIGHTS => {
            world.spawn((
                AreaLight3d {
                    intensity: 5.,
                    range: 6.,
                    ..Default::default()
                },
                pose,
            ));
        }
        Spec::LOCAL_SHADOWS => {
            world.spawn((
                PointLight {
                    shadows_enabled: true,
                    range: 6.,
                    intensity: 5.,
                    ..Default::default()
                },
                pose,
            ));
        }
        Spec::COOKIES => {
            world.spawn((
                PointLight {
                    intensity: 5.,
                    range: 6.,
                    shadows_enabled: false,
                    ..Default::default()
                },
                cookie(),
                pose,
            ));
        }
        Spec::DIRECTIONAL_SHADOW => {
            sun(world, true);
        }
        Spec::GI => {
            world.spawn((
                IrradianceProbe3d::new(
                    Vec3::splat(5.),
                    IrradianceSh3d::from_constant(Color::rgb(0.4, 0.2, 0.1)),
                ),
                pose,
            ));
        }
        Spec::PROBES => {
            world.spawn((probe(), pose));
        }
        Spec::FOG => {
            world.entity_mut(eye).insert(Fog3d {
                mode: FogMode3d::Linear { start: 0., end: 6. },
                color: Color::rgb(0.1, 0.2, 0.4),
                ..Default::default()
            });
        }
        _ => assert_eq!(bit, Spec::default()),
    }
}

const BITS: [Spec; 7] = [
    Spec::AREA_LIGHTS,
    Spec::LOCAL_SHADOWS,
    Spec::COOKIES,
    Spec::DIRECTIONAL_SHADOW,
    Spec::GI,
    Spec::PROBES,
    Spec::FOG,
];
