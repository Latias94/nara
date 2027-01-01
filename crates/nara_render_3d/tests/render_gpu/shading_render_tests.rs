use nara_vfx_3d::{Decal3d, install_vfx_3d};
use std::{f32::consts::FRAC_PI_2, sync::Arc};

use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{
        Indices, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, MeshMorphTarget,
        MeshTopology, MorphDelta3d, TextureBinding3d, TextureUvSet, UvTransform2d, VertexSkin,
    },
};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::{Entity, Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp,
    ViewportRect, build_image_render_frame_packet,
    gpu::{
        GpuContext, PostProcessStage, RenderInput, RenderPass, RenderPassContext, RenderReport,
        Renderer, WgpuImageOutput, WgpuRenderError, post_process::HdrSettings,
    },
    graph::PassId,
};
use nara_scene::spatial::{MorphWeights3d, Transform, propagate_spatial, register_spatial};

use nara_render_3d::{
    Camera, CameraProjection, CameraShading3d, DirectionalLight, Fog3d, FogMode3d, Gpu3dPass,
    GtaoSettings, Mesh3d, MsaaSamples, Outline3d, PointLight, SkinnedMesh, StandardMaterial,
    geometry,
};

#[path = "../common/rooms.rs"]
mod fixture;
use crate::common::{read_image, wait_for_submission};

const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

const SAMPLE_MODES: [MsaaSamples; 2] = [MsaaSamples::Off, MsaaSamples::X4];

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shading_overrides_lighting_fog_and_decals_per_camera() {
    let mut world = World::new();
    let normal = material_texel(&mut world, 1, [230, 128, 204, 255]);
    let occlusion = material_texel(&mut world, 2, [64, 255, 255, 255]);
    let base = Vec3::new(0.8, 0.2, 0.04);
    let fog = Vec3::new(0.02, 0.15, 0.75);
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::new(8.0, 6.0)).unwrap()),
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::rgb(base.x, base.y, base.z),
                normal_texture: Some(normal),
                occlusion_texture: Some(occlusion),
                occlusion_strength: 0.6,
                double_sided: true,
                ..Default::default()
            })
            .unwrap(),
        )),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(6.0, 2.0, 0.25)).unwrap()),
        Transform::from_translation(Vec3::new(0.0, 1.0, -1.125)),
    ));
    let directional = world
        .spawn((
            DirectionalLight {
                shadows_enabled: true,
                ..Default::default()
            },
            Transform {
                rotation: Quat::from_rotation_x(-0.95),
                ..Default::default()
            },
        ))
        .id();
    let point = world
        .spawn((
            PointLight {
                range: 8.0,
                shadows_enabled: true,
                ..Default::default()
            },
            Transform::from_translation(Vec3::new(0.0, 3.0, 0.0)),
        ))
        .id();
    let decal_settings = Decal3d {
        color: Color::rgb(1.0, 0.0, 0.0),
        ..Default::default()
    };
    let decal = world
        .spawn((
            decal_settings,
            Transform {
                rotation: Quat::from_rotation_x(-FRAC_PI_2),
                ..Default::default()
            },
        ))
        .id();
    let camera_fog = Fog3d {
        color: Color::rgb(fog.x, fog.y, fog.z),
        mode: FogMode3d::Linear {
            start: 0.0,
            end: 1.0,
        },
        ..Default::default()
    };
    let left_camera = world
        .spawn((HdrSettings::linear(), Camera::pbr_3d(), camera_fog))
        .id();
    let right_camera = world
        .spawn((HdrSettings::linear(), Camera::pbr_3d(), camera_fog))
        .id();
    propagate_scene(&mut world);

    let mut probe = Probe::new(Extent2d::new(232, 128).unwrap());
    let eye = Vec3::new(0.0, 3.1, 6.0);
    let pose = look_to_mat4(eye, (Vec3::Y * 0.35 - eye).normalize(), Vec3::Y).inverse();
    let [left, right] = [(7, left_camera), (122, right_camera)].map(|(x, camera)| {
        probe.view(
            camera,
            ViewportRect::new(x, 9, 103, 109).unwrap(),
            pose,
            CameraProjection::default(),
        )
    });
    let right = ExtractedView {
        order: 1,
        load: ViewLoadOp::Load,
        ..right
    };
    let back_eye = Vec3::new(0.0, -3.1, 6.0);
    let back_pose = look_to_mat4(back_eye, -back_eye.normalize(), Vec3::Y).inverse();
    let back = probe.view(
        left_camera,
        left.viewport,
        back_pose,
        CameraProjection::default(),
    );
    let gtao = GtaoSettings {
        half_resolution: false,
        enabled: true,
        radius: 1.25,
        intensity: 1.0,
    };
    let ground_open = Vec3::new(0.0, 0.0, 1.55);
    let material_ao = Vec3::splat(1.0 + 0.6 * (64.0 / 255.0 - 1.0));
    let mapped_normal = Vec3::new(230.0, 204.0, 127.0) * (2.0 / 255.0) - Vec3::ONE;
    let normal_rgb = |normal: Vec3| normal.normalize() * 0.5 + Vec3::splat(0.5);

    for samples in SAMPLE_MODES {
        for camera in [left_camera, right_camera] {
            world
                .get_mut::<Camera>(camera)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .msaa = samples;
        }
        world.entity_mut(left_camera).insert(gtao);
        set_shading(&mut world, left_camera, CameraShading3d::Lit);
        let (lit, lit_report) = probe.read(&world, [left]);
        assert_color(probe.at(&lit, left, ground_open), fog);
        let lit_draws = lit_report.draw_calls(RenderFrameTarget::Image(probe.image));

        set_shading(&mut world, left_camera, CameraShading3d::Unlit);
        // Settle temporal Hi-Z history for this MSAA mode before comparing steady-state writes.
        let _ = probe.read(&world, [left]);
        let (unlit, unlit_report) = probe.read(&world, [left]);
        assert_color(probe.at(&unlit, left, ground_open), base);
        let unlit_draws = unlit_report.draw_calls(RenderFrameTarget::Image(probe.image));
        // Shadow-casting lights and the projected decal add draws to Lit only.
        assert!(lit_draws > unlit_draws + 3, "{samples:?}");
        world
            .get_mut::<DirectionalLight>(directional)
            .unwrap()
            .shadows_enabled = false;
        world.get_mut::<PointLight>(point).unwrap().shadows_enabled = false;
        world.entity_mut(decal).remove::<Decal3d>();
        world.entity_mut(left_camera).remove::<GtaoSettings>();
        let (without_effects, without_effects_report) = probe.read(&world, [left]);
        assert_eq!(unlit, without_effects, "{samples:?}");
        assert_eq!(
            unlit_draws,
            without_effects_report.draw_calls(RenderFrameTarget::Image(probe.image))
        );
        assert_eq!(
            unlit_report.work.issued_buffer_write_calls,
            without_effects_report.work.issued_buffer_write_calls
        );
        world
            .get_mut::<DirectionalLight>(directional)
            .unwrap()
            .shadows_enabled = true;
        world.get_mut::<PointLight>(point).unwrap().shadows_enabled = true;
        world.entity_mut(decal).insert(decal_settings);

        set_shading(&mut world, left_camera, CameraShading3d::Normals);
        world.entity_mut(left_camera).insert(gtao);
        let (mixed, _) = probe.read(&world, [left, right]);
        assert_color(
            probe.at(&mixed, left, ground_open),
            normal_rgb(mapped_normal),
        );
        assert_color(probe.at(&mixed, right, ground_open), fog);
        let (back_pixels, _) = probe.read(&world, [back]);
        assert_color(
            probe.at(&back_pixels, back, ground_open),
            normal_rgb(mapped_normal * Vec3::new(1.0, -1.0, 1.0)),
        );

        set_shading(&mut world, left_camera, CameraShading3d::AmbientOcclusion);
        world.entity_mut(left_camera).remove::<GtaoSettings>();
        let (material, _) = probe.read(&world, [left]);
        assert_color(probe.at(&material, left, ground_open), material_ao);
        world.entity_mut(left_camera).insert(gtao);
        let (combined, _) = probe.read(&world, [left]);
        assert_color(probe.at(&combined, left, ground_open), material_ao);
        let darker = (-3..=3)
            .filter(|&x| {
                let contact = Vec3::new(x as f32 * 0.28, 0.0, -0.7);
                probe.at(&material, left, contact)[0]
                    .saturating_sub(probe.at(&combined, left, contact)[0])
                    >= 5
            })
            .count();
        assert!(
            darker >= 5,
            "{samples:?}: only {darker} contact pixels darkened"
        );

        // Un-fogged mixed-view check: a non-Lit left view must not disable shadows, decals,
        // or GTAO on an accompanying Lit right view in the same frame.
        world.entity_mut(right_camera).remove::<Fog3d>();
        world.entity_mut(right_camera).insert(gtao);
        let right_solo = ExtractedView {
            load: ViewLoadOp::Clear(Color::BLACK),
            ..right
        };
        let (lit_right, _) = probe.read(&world, [right_solo]);
        let decal_pixel = probe.at(&lit_right, right, Vec3::ZERO);
        assert!(
            decal_pixel[0] > decal_pixel[2].saturating_add(40),
            "{samples:?}: expected projected red decal on Lit right view, got {decal_pixel:?}"
        );
        for shading in [CameraShading3d::Normals, CameraShading3d::Wireframe] {
            set_shading(&mut world, left_camera, shading);
            let (mixed_clear, _) = probe.read(&world, [left, right]);
            for sample_point in [Vec3::ZERO, Vec3::new(0.0, 0.0, -0.7), ground_open] {
                assert_eq!(
                    probe.at(&mixed_clear, right, sample_point),
                    probe.at(&lit_right, right, sample_point),
                    "{samples:?} {shading:?}: Lit right view diverged at {sample_point:?}"
                );
            }
        }
        world.entity_mut(right_camera).insert(camera_fog);
        world.entity_mut(right_camera).remove::<GtaoSettings>();
        set_shading(&mut world, left_camera, CameraShading3d::AmbientOcclusion);
        probe.assert_steady_state(&world, [left]);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn wireframe_draws_deformed_edges_and_preserves_outline_and_view_depth() {
    let mut world = World::new();
    let corners = [(-1.8, -1.4), (1.8, -1.4), (1.8, 1.4), (-1.8, 1.4)];
    let deformed = MeshAsset::new(
        corners.map(|(x, y)| Vec3::new(x - 5.0, y, 0.0)).to_vec(),
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1.0, 0.0, 0.0, 0.0]
                };
                4
            ]),
            ..Default::default()
        },
    )
    .unwrap()
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Dense(vec![Vec3::X * 2.3; 4])),
            ..Default::default()
        }],
        vec![0.0],
    )
    .unwrap();
    world.spawn((
        Mesh3d::from_mesh(Arc::new(deformed)),
        SkinnedMesh::new(vec![Mat4::from_translation(Vec3::X * 2.7)]).unwrap(),
        MorphWeights3d { weights: vec![1.0] },
        Outline3d::VISIBLE.with_color(Color::rgb(1.0, 0.0, 0.0)),
    ));
    let occluder_mesh = mesh(
        vec![
            Vec3::new(-0.55, -0.65, 1.0),
            Vec3::new(0.55, -0.65, 1.0),
            Vec3::new(0.55, 0.65, 1.0),
            Vec3::new(-0.55, 0.65, 1.0),
        ],
        vec![0, 1, 3, 1, 2, 3],
        MeshTopology::TriangleList,
    );
    let occluder = world.spawn_empty().id();
    // Keep the line and point probes outside the selected silhouette, where the outline
    // filter would tint the wireframe at the holes these primitives make in the mask.
    let line = Vec3::new(-2.1, 0.82, 0.6);
    world.spawn(mesh(
        vec![line - Vec3::X * 0.14, line + Vec3::X * 0.14],
        vec![0, 1],
        MeshTopology::LineList,
    ));
    let point = Vec3::new(2.14, -1.0, 0.6);
    let point_offset = Vec3::X * -4.28;
    let points = mesh(vec![point], vec![0], MeshTopology::PointList);
    world.spawn(points.clone());
    world.spawn((points, Transform::from_translation(point_offset)));
    let camera = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        shading: CameraShading3d::Wireframe,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            HdrSettings::linear(),
        ))
        .id();
    propagate_scene(&mut world);

    let mut probe = Probe::new(Extent2d::new(128, 96).unwrap());
    probe
        .renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::ThreeD,
            PassId("test.shading_overlay_depth"),
            ViewDepthProbe,
        )
        .unwrap();
    probe
        .renderer
        .passes_mut()
        .register_post_process(
            PassId("test.shading_outline"),
            PostProcessStage::AfterToneMapping,
            nara_render_3d::selection_outline_3d(),
        )
        .unwrap();
    let extent = probe.image.extent();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let pose = Mat4::from_translation(Vec3::Z * 5.0);
    let hidden = Vec3::new(0.28, 0.28 * 1.4 / 1.8, 0.0);
    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        for projection in [
            CameraProjection::Orthographic {
                zoom: 1.0,
                height: 4.0,
                near: 0.1,
                far: 20.0,
            },
            CameraProjection::Perspective {
                fov_y: 0.74,
                near: 0.1,
                far: None,
            },
        ] {
            let view = probe.view(camera, viewport, pose, projection);
            let (revealed, _) = probe.read(&world, [view]);
            let covers = |pixels: &[[u8; 4]], world| {
                let p = view.world_to_viewport_3d(world).unwrap();
                (-1..=1).any(|dy| {
                    (-1..=1).any(|dx| {
                        let (x, y) = ((p.x as i32 + dx) as usize, (p.y as i32 + dy) as usize);
                        let pixel = pixels[y * extent.width as usize + x];
                        pixel[1] >= 105 && pixel[2] >= 105 && pixel[0] < pixel[1]
                    })
                })
            };
            assert!(
                covers(&revealed, hidden),
                "{samples:?} {projection:?}: expected unoccluded diagonal"
            );
            world.entity_mut(occluder).insert(occluder_mesh.clone());
            propagate_scene(&mut world);
            let (pixels, report) = probe.read(&world, [view]);
            assert!(
                !covers(&pixels, hidden),
                "{samples:?} {projection:?}: back edge leaked through"
            );
            for position in [
                Vec3::new(1.3, 1.3 * 1.4 / 1.8, 0.0),
                line,
                point,
                point + point_offset,
            ] {
                assert!(
                    covers(&pixels, position),
                    "{samples:?} {projection:?}: missing edge at {position:?}, center pixel {:?}",
                    probe.at(&pixels, view, position)
                );
            }
            assert_eq!(
                report.world_instances(RenderFrameTarget::Image(probe.image)),
                5
            );
            assert!(
                pixels
                    .iter()
                    .filter(|p| p[0] > 170 && p[1] < 50 && p[2] < 50)
                    .count()
                    > 20
            );
            probe.assert_steady_state(&world, [view]);
            world.entity_mut(occluder).remove::<Mesh3d>();
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn wireframe_renders_sloped_triangles_without_depth_fighting() {
    let mut world = World::new();
    let rotation = Quat::from_rotation_x(0.85) * Quat::from_rotation_y(0.65);
    let transform = Transform {
        rotation,
        ..Default::default()
    };
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::new(4.0, 4.0)).unwrap()),
        transform,
    ));
    let camera = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        shading: CameraShading3d::Wireframe,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            HdrSettings::linear(),
        ))
        .id();
    propagate_scene(&mut world);

    let mut probe = Probe::new(Extent2d::new(160, 120).unwrap());
    let extent = probe.image.extent();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let pose = Mat4::from_translation(Vec3::Z * 6.0);
    // Plane diagonal runs between (-2, 0, -2) and (2, 0, 2) in local space.
    let corner_a = rotation * Vec3::new(-2.0, 0.0, -2.0);
    let corner_b = rotation * Vec3::new(2.0, 0.0, 2.0);

    for samples in SAMPLE_MODES {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        for projection in [
            CameraProjection::Orthographic {
                zoom: 1.0,
                height: 5.0,
                near: 0.1,
                far: 20.0,
            },
            CameraProjection::Perspective {
                fov_y: 0.74,
                near: 0.1,
                far: None,
            },
        ] {
            let view = probe.view(camera, viewport, pose, projection);
            let (pixels, _) = probe.read(&world, [view]);
            for t in [0.15_f32, 0.25, 0.35, 0.5, 0.65, 0.75, 0.85] {
                let sample = corner_a.lerp(corner_b, t);
                let p = view.world_to_viewport_3d(sample).unwrap();
                let hit = (-1..=1).any(|dy| {
                    (-1..=1).any(|dx| {
                        let (x, y) = ((p.x as i32 + dx) as usize, (p.y as i32 + dy) as usize);
                        let pixel = pixels[y * extent.width as usize + x];
                        pixel[1] >= 105 && pixel[2] >= 105 && pixel[0] < pixel[1]
                    })
                });
                assert!(
                    hit,
                    "{samples:?} {projection:?}: sloped wireframe edge dropped out at t={t} ({sample:?})"
                );
            }
        }
    }
}

struct ViewDepthProbe;

impl RenderPass for ViewDepthProbe {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let depth = context
            .view_depth()
            .expect("wireframe supplies depth to view overlays");
        assert_eq!(depth.format, DEPTH_FORMAT);
        assert_eq!(depth.view.texture().sample_count(), 1);
        assert!(
            context
                .begin_color_pass_with_view_depth("test.shading_depth", wgpu::LoadOp::Load)
                .is_some()
        );
        Ok(())
    }
}

fn set_shading(world: &mut World, camera: Entity, shading: CameraShading3d) {
    world
        .get_mut::<Camera>(camera)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .shading = shading;
}

fn propagate_scene(world: &mut World) {
    register_spatial(world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(world);
}

fn mesh(positions: Vec<Vec3>, indices: Vec<u16>, topology: MeshTopology) -> Mesh3d {
    Mesh3d::from_mesh(Arc::new(
        MeshAsset::from_streams(
            positions,
            Indices::U16(indices),
            MeshAttributes::default(),
            topology,
            Vec::new(),
        )
        .unwrap(),
    ))
}

fn material_texel(world: &mut World, id: u8, pixel: [u8; 4]) -> TextureBinding3d {
    let image = AssetProductRef::from_bytes([id; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(image)
        .unwrap();
    world.get_resource_or_init::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixel.to_vec(),
        )
        .unwrap(),
    );
    TextureBinding3d {
        texture: image.into(),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        uv_set: TextureUvSet::Uv0,
        uv_transform: UvTransform2d::IDENTITY,
    }
}

fn assert_color(actual: [u8; 4], expected: Vec3) {
    let expected = expected.to_array().map(|linear| {
        let srgb = if linear <= 0.0031308 {
            12.92 * linear
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        (srgb * 255.0).round() as u8
    });
    assert!(
        actual[..3]
            .iter()
            .zip(expected)
            .all(|(&a, b)| a.abs_diff(b) <= 2),
        "{actual:?} != {expected:?}"
    );
    assert_eq!(actual[3], 255);
}

struct Probe {
    renderer: Renderer,
    gpu: GpuContext,
    image: RenderImagePacket,
    generation: RenderFrameSourceGeneration,
    sequence: u64,
}

impl Probe {
    fn new(extent: Extent2d) -> Self {
        let gpu = crate::request_gpu();
        println!(
            "3D shading readback on {:?}",
            gpu.adapter().get_info().backend
        );
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, {
                let mut pass = Gpu3dPass::default();
                install_vfx_3d(&mut pass);
                pass
            })
            .unwrap();
        Self {
            renderer,
            gpu,
            image: RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
                .unwrap(),
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            sequence: 0,
        }
    }

    fn view(
        &self,
        camera_entity: Entity,
        viewport: ViewportRect,
        pose: Mat4,
        projection: CameraProjection,
    ) -> ExtractedView {
        ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            target: RenderTarget::Image(self.image.image()),
            order: 0,
            viewport,
            mapping: projection.view_mapping(pose, viewport).unwrap().into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        }
    }

    fn render(
        &mut self,
        world: &World,
        views: impl IntoIterator<Item = ExtractedView>,
    ) -> (WgpuImageOutput, RenderReport) {
        self.sequence += 1;
        let mut extracted = ExtractedViews::default();
        for view in views {
            extracted.push(view);
        }
        let frame =
            build_image_render_frame_packet(self.generation, self.sequence, &extracted, self.image)
                .unwrap()
                .unwrap();
        self.renderer
            .render_to_image(world, &RenderInput::capture(world, frame))
            .unwrap()
    }

    fn read(
        &mut self,
        world: &World,
        views: impl IntoIterator<Item = ExtractedView>,
    ) -> (Vec<[u8; 4]>, RenderReport) {
        let (output, report) = self.render(world, views);
        let pixels = read_image(&self.gpu, &output);
        self.renderer.check_errors().unwrap();
        (pixels, report)
    }

    fn at(&self, pixels: &[[u8; 4]], view: ExtractedView, point: Vec3) -> [u8; 4] {
        let p = view.world_to_viewport_3d(point).unwrap();
        self.pixel(pixels, p.x as usize, p.y as usize)
    }

    fn pixel(&self, pixels: &[[u8; 4]], x: usize, y: usize) -> [u8; 4] {
        pixels[y * self.image.extent().width as usize + x]
    }

    fn assert_steady_state(&mut self, world: &World, views: [ExtractedView; 1]) {
        for _ in 0..8 {
            let (output, report) = self.render(world, views);
            drop(output);
            wait_for_submission(&self.gpu, report.submission);
            assert_eq!(report.work.created_buffer_calls, 0);
            assert_eq!(report.work.created_texture_calls, 0);
        }
        self.renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn visibility_readback_reacts_to_portals_and_software_depth() {
    use nara_render_3d::{
        MeshletCullingSeam, MeshletData3d, PortalLink3d, PortalRoomId, SoftwareOccluder3d,
        SoftwareOccluderConfig,
    };
    let mut world = World::new();
    let door = fixture::rooms(&mut world);
    world.insert_resource(SoftwareOccluderConfig::default());
    world.insert_resource(MeshletCullingSeam);
    let mut wall = SoftwareOccluder3d::quad_occluder(Vec2::ONE);
    wall.enabled = false;
    let wall = world.spawn((wall, Transform::from_xyz(0., 0., -2.))).id();
    let mesh = geometry::quad(Vec2::splat(1.5)).unwrap();
    world.spawn((
        MeshletData3d::new(mesh.clone(), 1).unwrap(),
        Mesh3d::from_mesh(mesh),
        PortalRoomId(1),
        Transform::from_xyz(0., 0., -4.),
    ));
    let camera = world
        .spawn((
            HdrSettings::linear(),
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        shading: CameraShading3d::Unlit,
                        ..Default::default()
                    },
                ),
                ..Camera::pbr_3d()
            },
        ))
        .id();
    let auxiliary = world
        .spawn((
            HdrSettings::linear(),
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        shading: CameraShading3d::Unlit,
                        ..Default::default()
                    },
                ),
                ..Camera::pbr_3d()
            },
        ))
        .id();
    world
        .entity_mut(camera)
        .insert(nara_render_3d::PortalVisibilityCamera3d);
    propagate_scene(&mut world);
    let extent = Extent2d::new(128, 96).unwrap();
    let mut probe = Probe::new(extent);
    let view = probe.view(
        camera,
        ViewportRect::new(0, 0, 128, 96).unwrap(),
        Mat4::IDENTITY,
        CameraProjection::default(),
    );
    // Same location in the closed room, independent auxiliary camera.
    let aux_view = probe.view(
        auxiliary,
        ViewportRect::new(0, 0, 128, 96).unwrap(),
        Mat4::IDENTITY,
        CameraProjection::default(),
    );
    let (pixels, _) = probe.read(&world, [aux_view]);
    assert!(probe.pixel(&pixels, 64, 48)[0] > 128);
    for (name, open, enabled) in [
        ("closed", false, false),
        ("open", true, false),
        ("occluded", true, true),
        ("restored", true, false),
    ] {
        world.get_mut::<PortalLink3d>(door).unwrap().open = open;
        world.get_mut::<SoftwareOccluder3d>(wall).unwrap().enabled = enabled;
        let (pixels, _) = probe.read(&world, [view]);
        crate::common::capture_pixels(name, MsaaSamples::Off, extent, &pixels);
        let center = probe.pixel(&pixels, 64, 48);
        assert_eq!(center[0] > 128, open && !enabled, "{name} {center:?}");
        assert_eq!(probe.pixel(&pixels, 0, 0)[..3], [0; 3]);
    }
}

fn diagnostic_view(
    probe: &Probe,
    world: &mut World,
    mode: nara_render_3d::RenderDebugView3d,
) -> ExtractedView {
    let camera = world
        .spawn((Camera::pbr_3d(), HdrSettings::linear(), mode))
        .id();
    // Verify that a diagnostic also overrides the wireframe raster path.
    set_shading(world, camera, CameraShading3d::Wireframe);
    probe.view(
        camera,
        ViewportRect::from_extent(probe.image.extent()).unwrap(),
        Mat4::IDENTITY,
        CameraProjection::Orthographic {
            zoom: 1.,
            height: 8.,
            near: 0.1,
            far: 50.,
        },
    )
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn cascade_debug_colors_follow_receiver_depth_and_overlap() {
    let mut world = World::new();
    let mut probe = Probe::new(Extent2d::new(192, 128).unwrap());
    let view = diagnostic_view(
        &probe,
        &mut world,
        nara_render_3d::RenderDebugView3d::ShadowCascades,
    );
    world.insert_resource(nara_render_3d::ShadowConfig3d {
        shadow_distance: 30.,
        cascade_overlap: 0.1,
        cascade_resolution: 512,
        ..Default::default()
    });
    world.spawn(DirectionalLight {
        shadows_enabled: true,
        ..Default::default()
    });
    let points = [5., 9.7, 15., 25., 35.].map(|depth| Vec3::NEG_Z * depth);
    let points = std::array::from_fn::<_, 5, _>(|i| points[i] + Vec3::X * (2. * i as f32 - 4.));
    for point in points {
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.5, 2., 0.2)).unwrap()),
            Transform::from_translation(point),
            StandardMaterial::default(),
        ));
    }
    propagate_scene(&mut world);
    let (pixels, _) = probe.read(&world, [view]);
    let [green, cyan, amber, sky, far] = points.map(|p| probe.at(&pixels, view, p));
    assert!(
        green[1] > 190 && green[0] < 100 && green[2] < 140,
        "{green:?}"
    );
    assert!(
        cyan[1] > 200 && cyan[2] > 200 && cyan[0] < cyan[1],
        "{cyan:?}"
    );
    assert!(
        amber[0] > amber[1] && amber[1] > 160 && amber[2] < 95,
        "{amber:?}"
    );
    assert!(sky[2] > 200 && sky[1] > 135 && sky[0] < 100, "{sky:?}");
    assert!(
        far[2] > far[0] && far[0] > far[1] && far[2] < 150,
        "{far:?}"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn cluster_debug_counts_local_lights_and_lit_decals_without_directionals() {
    let mut world = World::new();
    let mut probe = Probe::new(Extent2d::new(96, 96).unwrap());
    let view = diagnostic_view(
        &probe,
        &mut world,
        nara_render_3d::RenderDebugView3d::ClusterDensity,
    );
    let point = Vec3::NEG_Z * 5.;
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(2.)).unwrap()),
        Transform::from_translation(point),
        StandardMaterial::default(),
    ));
    world.spawn(DirectionalLight::default());
    propagate_scene(&mut world);
    let (pixels, _) = probe.read(&world, [view]);
    assert_color(
        probe.at(&pixels, view, point),
        Vec3::new(0.015, 0.028, 0.07),
    );
    for _ in 0..8 {
        world.spawn((
            PointLight {
                range: 10.,
                ..Default::default()
            },
            Transform::from_translation(point + Vec3::Z * 2.),
        ));
    }
    propagate_scene(&mut world);
    let (pixels, _) = probe.read(&world, [view]);
    assert_color(probe.at(&pixels, view, point), Vec3::new(1., 0.375, 0.015));
    // The ninth entry must contribute to density without painting its own white tint.
    world.spawn((
        Decal3d {
            mode: nara_vfx_3d::DecalMode3d::ClusteredLitPbr,
            ..Decal3d::new(Vec3::splat(2.))
        },
        Transform::from_translation(point + Vec3::Z),
    ));
    propagate_scene(&mut world);
    let (pixels, _) = probe.read(&world, [view]);
    assert_color(probe.at(&pixels, view, point), Vec3::new(1., 0.33, 0.015));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn lod_debug_distinguishes_mesh_bands_and_baked_impostors_on_both_draw_paths() {
    use nara_asset::{
        TextureRef,
        model::{AlphaMode, CustomShaderBinding3d, CustomShaderTexture3d},
    };
    use nara_pbr_shader::{
        OctahedralImpostorParameters, Shader3dAsset, builtin_octahedral_impostor_material,
    };
    use nara_render_3d::{
        GpuDrivenConfig, GpuDrivenMode, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances,
        MultiMeshLod3d, RenderDebugView3d,
    };
    use nara_render_data_3d::impostor::{
        ImpostorSubMesh, OctahedralImpostorBakeConfig, OctahedralImpostorFrameMode,
        bake_octahedral_impostor, build_impostor_billboard_mesh,
    };
    let mut world = World::new();
    let mut probe = Probe::new(Extent2d::new(192, 128).unwrap());
    let view = diagnostic_view(&probe, &mut world, RenderDebugView3d::LodLevel);
    let mesh = geometry::cuboid(Vec3::new(1.8, 1.7, 1.)).unwrap();
    let config = OctahedralImpostorBakeConfig {
        grid_size: 5,
        cell_size: 64,
        gutter_px: 2,
        mode: OctahedralImpostorFrameMode::FullOctahedron,
    };
    let atlas = bake_octahedral_impostor(config, &[ImpostorSubMesh::new(&mesh)]).unwrap();
    let quad = build_impostor_billboard_mesh(&atlas.manifest).unwrap();
    let shader = AssetProductRef::from_bytes([21; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<Shader3dAsset>(shader)
        .unwrap();
    world
        .get_resource_or_init::<Assets<Shader3dAsset>>()
        .insert(handle, builtin_octahedral_impostor_material().unwrap());
    let material = Material3dAsset::new(Material3dDescriptor {
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        double_sided: true,
        emissive: nara_core::LinearRgb::new(1., 0., 0.),
        custom_shader: Some(Box::new(CustomShaderBinding3d {
            shader,
            interface_digest: None,
            parameters: OctahedralImpostorParameters {
                grid_size: config.grid_size,
                cell_size: config.cell_size,
                gutter_px: config.gutter_px,
                full_sphere: true,
            }
            .parameters(),
            textures: [atlas.base_color_alpha, atlas.normal_depth_roughness]
                .into_iter()
                .enumerate()
                .map(|(slot, image)| CustomShaderTexture3d {
                    slot: slot as u32,
                    texture: TextureRef::inline(image),
                    sampler: SamplerDescriptor::LINEAR_CLAMP,
                })
                .collect(),
        })),
        ..Default::default()
    })
    .unwrap();
    let points = [
        Vec3::new(-3., 0., -4.),
        Vec3::new(0., 0., -10.),
        Vec3::new(3., 0., -16.),
    ];
    let instances = MultiMesh3dInstances::new(
        points
            .map(|position| MultiMesh3dInstance {
                transform: nara_core::Affine3A::from_translation(position),
                ..Default::default()
            })
            .to_vec(),
    )
    .unwrap();
    let multi = MultiMesh3d::from_mesh(mesh.clone(), instances).with_lods([
        MultiMeshLod3d {
            mesh: mesh.into(),
            material: None,
            min_distance: 7.,
            max_screen_fraction: None,
        },
        MultiMeshLod3d {
            mesh: quad.0,
            material: Some(Arc::new(material).into()),
            min_distance: 13.,
            max_screen_fraction: None,
        },
    ]);
    world.spawn((multi, StandardMaterial::default()));
    propagate_scene(&mut world);
    for mode in [GpuDrivenMode::CpuDirect, GpuDrivenMode::Indirect] {
        world.insert_resource(GpuDrivenConfig::new(mode));
        // Allow asynchronous admission of the cooked custom material.
        for _ in 0..4 {
            probe.read(&world, [view]);
        }
        let (pixels, _) = probe.read(&world, [view]);
        let submitted = probe
            .renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .view_submission_stats(view.target, view.id)
            .unwrap();
        assert_eq!(
            submitted.indirect_draw_calls + submitted.native_mdi_calls > 0,
            mode == GpuDrivenMode::Indirect,
            "{mode:?}: {submitted:?}"
        );
        let [green, yellow, magenta] = points.map(|p| probe.at(&pixels, view, p));
        assert!(
            green[1] > 190 && green[0] < 100 && green[2] < 130,
            "{mode:?}: {green:?}"
        );
        assert!(
            yellow[0] > 190 && yellow[1] > 190 && yellow[2] < 100,
            "{mode:?}: {yellow:?}"
        );
        assert!(
            magenta[0] > 190 && magenta[2] > 190 && magenta[1] < 135,
            "{mode:?}: {magenta:?}"
        );
    }
}
