use super::*;
use nara_render_3d::DecalFrustum3d;
use nara_render_3d::{
    DecalTargets3d, EffectView3d, RenderEffects3d, SortedTransparency3d, ViewVisibility,
};
use nara_render_core::gpu::{GpuAllocationId, RenderTargetView};
use nara_render_data::RenderLayers;
use std::sync::atomic::{AtomicUsize, Ordering};

struct EmptyEffect {
    calls: Arc<AtomicUsize>,
    unrelated: wgpu::BindGroup,
    decals: Vec<nara_render_data_3d::LitDecalItem3d>,
}

impl SortedTransparency3d for EmptyEffect {
    fn instance_count(&self) -> usize {
        1
    }

    fn draw_before(&mut self, pass: &mut wgpu::RenderPass<'_>, _: f32) -> usize {
        self.calls.fetch_add(1, Ordering::Relaxed);
        for slot in 0..3 {
            pass.set_bind_group(slot, &self.unrelated, &[]);
        }
        0
    }
}

impl RenderEffects3d for EmptyEffect {
    fn lit_decals_snapshot(&self) -> &[nara_render_data_3d::LitDecalItem3d] {
        &self.decals
    }
    fn needs_scene_lighting(&self) -> bool {
        true
    }
    fn begin_frame(&mut self, _: u64, _: &[&RenderFramePacket]) {}
    fn abort_frame(&mut self) {}
    fn clear_caches(&mut self) {}
    fn extract(
        &mut self,
        _: &World,
        _: RenderTarget,
        _: RenderLayers,
        _: &dyn Fn(nara_ecs::Entity, RenderLayers, Option<nara_core::BoundingSphere>) -> bool,
        _: &mut dyn Iterator<Item = (RenderLayers, DecalFrustum3d)>,
    ) {
    }
    fn select_target(&mut self, _: RenderTarget) {}
    fn has_decals(&self, _: &ViewVisibility, _: &DecalFrustum3d) -> bool {
        false
    }
    fn has_transparency(&self, _: &ViewVisibility) -> bool {
        true
    }
    fn record_decals(
        &mut self,
        _: &mut RenderPassContext<'_>,
        _: EffectView3d<'_>,
        _: DecalTargets3d<'_>,
    ) -> Result<(), WgpuRenderError> {
        unreachable!()
    }
    fn prepare_transparency(
        &mut self,
        _: &mut RenderPassContext<'_>,
        view: EffectView3d<'_>,
        _: RenderTargetView<'_>,
        _: RenderTargetView<'_>,
        _: Option<GpuAllocationId>,
    ) -> Result<Option<&mut dyn SortedTransparency3d>, WgpuRenderError> {
        assert!(view.scene_lighting_layout.is_some() && view.scene_lighting_group.is_some());
        Ok(Some(self))
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn transparent_batches_restore_bindings_after_zero_draw_effect() {
    let gpu = request_gpu();
    let image = image_target(64, 32).with_post_process_mode(PostProcessMode::Disabled);
    let mut world = scene_world();
    let material = unlit(
        Color::WHITE,
        AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
    );
    for (x, z) in [(-1., -3.), (1., -2.)] {
        spawn_quad(
            &mut world,
            Vec2::splat(0.6),
            Vec3::new(x, 0., z),
            material.clone(),
        );
    }
    let camera = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::Off,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            HdrSettings::linear(),
        ))
        .id();
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let calls = Arc::new(AtomicUsize::new(0));
    let layout = gpu
        .device()
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[],
        });
    let unrelated = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &layout,
        entries: &[],
    });
    let mut pass = Gpu3dPass::default();
    pass.set_effects(EmptyEffect {
        calls: calls.clone(),
        unrelated,
        decals: vec![],
    });
    let mut renderer = renderer(&gpu, pass);
    let (output, _) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    let pixels = common::read_image(&gpu, &output);
    common::capture_pixels(
        "zero-draw-effect",
        MsaaSamples::Off,
        image.extent(),
        &pixels,
    );
    renderer.check_errors().unwrap();
    assert!(calls.load(Ordering::Relaxed) >= 2);
    for x in [16, 48] {
        assert_eq!(raster_pixel(&pixels, image.extent(), x, 16), [255; 4]);
    }
    assert_eq!(
        raster_pixel(&pixels, image.extent(), 32, 16),
        [0, 0, 0, 255]
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn clustered_decal_only_atlas_respects_receivers_and_lit_effect_without_transparent_meshes() {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_core::{Affine3A, BoundingSphere, Vec4};
    use nara_render_data_3d::{DecalCoverage3d, LitDecalItem3d, NotDecalReceiver};
    let gpu = request_gpu();
    let mut world = scene_world();
    let image = image_target(256, 128).with_post_process_mode(PostProcessMode::Disabled);
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let center = Vec3::NEG_Z * 3.;
    let receiver = spawn_quad(
        &mut world,
        Vec2::new(1.8, 0.9),
        center,
        StandardMaterial::default(),
    );
    let decal = LitDecalItem3d {
        entity: world.spawn_empty().id(),
        world: Affine3A::from_translation(center),
        bounds: BoundingSphere::new(center, 1.2).unwrap(),
        layers: RenderLayers::default(),
        half_extents: Vec3::new(0.8, 0.8, 0.2),
        color: Color::WHITE,
        coverage: DecalCoverage3d::Ellipse { feather: 0.3 },
        order: 0,
        uv_rect: Vec4::new(0., 0., 1., 1.),
        angle_fade: None,
        distance_fade: None,
        albedo_texture: Some(
            ImageAsset::new(
                ImageExtent::new(1, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                vec![255, 0, 0, 255],
            )
            .unwrap(),
        ),
        normal_texture: None,
        normal_rg: false,
        orm_texture: None,
        roughness: 0.5,
        metallic: 0.,
        emissive_strength: 1.,
        normal_strength: 1.,
        affect_mask: Default::default(),
    };
    propagate_scene(&mut world);
    let layout = gpu
        .device()
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[],
        });
    let unrelated = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &layout,
        entries: &[],
    });
    let mut pass = Gpu3dPass::default();
    let calls = Arc::new(AtomicUsize::new(0));
    pass.set_effects(EmptyEffect {
        calls: calls.clone(),
        unrelated,
        // Invisible lower-order decals must not consume the per-camera admission limit.
        decals: {
            let mut hidden = decal.clone();
            hidden.order = -1;
            hidden.bounds = BoundingSphere::new(Vec3::Z * 100., 1.).unwrap();
            hidden.world = Affine3A::from_translation(hidden.bounds.center());
            let mut items = vec![hidden; 2048];
            items.push(decal);
            items
        },
    });
    let mut renderer = renderer(&gpu, pass);
    for enabled in [true, false, true] {
        if enabled {
            world.entity_mut(receiver).remove::<NotDecalReceiver>();
        } else {
            world.entity_mut(receiver).insert(NotDecalReceiver);
        }
        let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
        let (output, _) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        let pixels = common::read_image(&gpu, &output);
        renderer.check_errors().unwrap();
        let pixel = |x| raster_pixel(&pixels, image.extent(), x, 64);
        common::capture_pixels(
            if enabled {
                "clustered-decal"
            } else {
                "excluded"
            },
            MsaaSamples::Off,
            image.extent(),
            &pixels,
        );
        assert_eq!(
            pixel(128)[0].saturating_sub(pixel(128)[1]) > 100,
            enabled,
            "{:?}",
            pixel(128)
        );
        assert!(pixel(32)[0].abs_diff(pixel(32)[1]) < 25);
    }
    assert!(calls.load(Ordering::Relaxed) > 0);
}
