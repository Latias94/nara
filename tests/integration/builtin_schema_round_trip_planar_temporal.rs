use nara_asset::model::Material3dDescriptor;
use nara_core::{LinearRgb, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{Camera, Mesh3d, geometry};
use nara_render_core::{
    Extent2d, RenderTarget, RenderViewId,
    gpu::{
        PooledTextureDescriptor, RenderPass, RenderPassContext, RenderPassRegistry,
        WgpuRenderError, wgpu,
    },
    graph::PassId,
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::TaaSettings;
use nara_scene::spatial::GlobalTransform;
use nara_world_3d::{
    PlanarReflectionError, VolumetricClouds3d, Water3d, WaterPlanarReflectionRig3d,
    WaterPlanarReflections,
};

use super::support::*;

struct HistoryCheck {
    view: RenderViewId,
    target: RenderTarget,
    reflection: nara_asset::Handle<nara_render_core::RenderImage2d>,
    clouds: PooledTextureDescriptor,
}

impl RenderPass for HistoryCheck {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if context.frame.logical_target() != self.target {
            return Ok(());
        }
        let index = context.frame.frame_index();
        if index <= 16 {
            let temporal = context.view_frame_context_3d(self.view).unwrap().temporal;
            assert_eq!(temporal.reset_geometry, index == 1, "frame {index}");
            assert_eq!(temporal.reset_lighting, index == 1, "frame {index}");
            let histories = context.prepare_history_group(
                self.view,
                [
                    ("nara.world3d.clouds.history", self.clouds, false),
                    ("nara.world3d.clouds.geometry", self.clouds, false),
                ],
            )?;
            assert_eq!(
                histories.map(|history| history.history_valid),
                [index > 1; 2],
                "frame {index}"
            );
        }
        assert_eq!(
            context.frame_image_output(self.reflection).is_some(),
            index <= 16
        );
        Ok(())
    }
}

pub(super) fn run(capture_name: &str, register_taa: impl FnOnce(&mut RenderPassRegistry)) {
    let mut scene = Scene::new();
    let mut world = World::new();
    let camera = world
        .spawn((
            Camera::pbr_3d().with_render_layers(RenderLayers::DEFAULT.with(3)),
            TaaSettings::default(),
        ))
        .id();
    let mut main = view(
        camera,
        scene.destination,
        pose(Vec3::new(0.0, 4.0, 12.0), Vec3::new(0.0, 0.0, -4.0)),
        perspective(0.7),
    );
    main.view_layers = RenderLayers::DEFAULT.with(3).mask();
    let mut rig = WaterPlanarReflectionRig3d {
        plane_origin: Vec3::ZERO,
        plane_normal: Vec3::Y,
        reflection_layer_exclude: RenderLayers::NONE,
        target: image(scene.destination.extent()),
        camera_entity: world.spawn_empty().id(),
        view_id: RenderViewId::try_acquire().unwrap(),
    };
    let mut water = Water3d {
        render_layers: RenderLayers::layer(3),
        size: Vec2::splat(90.0),
        wave_amplitude: 0.0,
        fresnel_f0: 0.55,
        ssr_strength: 0.0,
        ..Default::default()
    };
    let reflection = rig.bind_water(&mut water);
    let surface = world
        .spawn((water, reflection, GlobalTransform::IDENTITY))
        .id();
    let clouds = world
        .spawn(VolumetricClouds3d {
            resolution_scale: 0.5,
            shadow_strength: 0.0,
            ..Default::default()
        })
        .id();
    light(&mut world, Vec3::new(0.2, 0.8, -0.4).normalize(), 2.0);
    shape(
        &mut world,
        Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(2.8)).unwrap()),
        Vec3::new(0.0, 1.6, -4.0),
        Material3dDescriptor {
            emissive: LinearRgb::new(8.0, 2.0, 0.3),
            ..Default::default()
        },
    );
    let extent = scene.destination.extent();
    let passes = scene.renderer.passes_mut();
    register_taa(passes);
    passes
        .register_overlay(
            PassId("test.reflection_histories"),
            HistoryCheck {
                view: main.id,
                target: main.target,
                reflection: reflection.0,
                clouds: PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::STORAGE_BINDING,
                    ..PooledTextureDescriptor::target(
                        Extent2d::new(extent.width / 2, extent.height / 2).unwrap(),
                        wgpu::TextureFormat::Rgba16Float,
                    )
                },
            },
        )
        .unwrap();

    for index in 1..=16 {
        let output = batch_with_reflection(&mut scene, &mut world, main, &rig);
        assert_eq!(output.images.len(), 2);
        let [(producer, mirror), (destination, result)] = output.images.as_slice() else {
            unreachable!()
        };
        assert_eq!(producer.image(), reflection.0);
        assert_eq!(*destination, scene.destination);
        assert_eq!(
            mirror.producer().unwrap().ticket(),
            result.producer().unwrap().ticket()
        );
        if index >= 5 {
            assert_no_allocations(&output.report);
        }
        if index == 16 {
            let bright = scene
                .hdr_pixels(mirror)
                .iter()
                .filter(|pixel| (0x4000..0x7c00).contains(&pixel[0]))
                .count();
            assert!(bright > 40, "HDR pixels above 2.0: {bright}");
            scene.capture(result, capture_name);
            world
                .resource_mut::<WaterPlanarReflections>()
                .publish(reflection.0, mirror.clone(), scene.renderer.context())
                .unwrap();
        }
    }
    let mut underwater = view(
        camera,
        scene.destination,
        pose(Vec3::new(0.0, -2.0, 12.0), Vec3::new(0.0, 0.0, -4.0)),
        perspective(0.7),
    );
    underwater.view_layers = main.view_layers;
    assert!(matches!(
        rig.prepare_reflection_view(&mut world, &underwater, scene.generation, 17),
        Err(PlanarReflectionError::InvalidPlane)
    ));
    assert!(
        world
            .resource_mut::<WaterPlanarReflections>()
            .remove(reflection.0)
            .is_none()
    );
    world.get_mut::<TaaSettings>(camera).unwrap().enabled = false;
    world.get_mut::<VolumetricClouds3d>(clouds).unwrap().enabled = false;
    let rejected = scene.render_batch(&world, underwater, None);
    let [(.., failed_reflection)] = rejected.images.as_slice() else {
        panic!("the underwater frame must still render")
    };
    let failed_reflection = scene.pixels(failed_reflection);
    drop(rejected);
    world
        .entity_mut(surface)
        .remove::<nara_world_3d::WaterPlanarReflection>();
    let fallback = scene.render_batch(
        &world,
        nara_render_core::ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            ..underwater
        },
        None,
    );
    let environment = scene.pixels(&fallback.images[0].1);
    let different = failed_reflection
        .iter()
        .zip(&environment)
        .filter(|(actual, expected)| actual.abs_diff(**expected) > 2)
        .count();
    assert_eq!(
        different, 0,
        "underwater fallback changed {different} pixel channels"
    );
}
