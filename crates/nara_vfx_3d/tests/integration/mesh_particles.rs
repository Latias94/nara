use std::{path::PathBuf, sync::Arc, time::Duration};

use nara_app::App;
use nara_asset::{
    AssetPlugin, AssetSlot, Assets, allocate_anonymous_handle,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{Indices, MeshAsset, MeshAttributes, MeshTopology, SubMeshRange},
};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3, Vec4, camera::rh::view::look_at_mat4};
use nara_ecs::Entity;
use nara_geometry_gen::MeshBuilder3d;
use nara_render_3d::{
    AmbientLight, Camera, CameraProjection, DirectionalLight, FeatureDescriptor, FeatureFlags,
    Mesh3d, MsaaSamples, RenderFeature3d, RenderFeature3dStage, StandardMaterial, ViewMetadata,
    WorldAccumulationFieldMetadata, WorldFieldBounds3d, WorldFieldShared,
    WorldHydrologyFieldMetadata, WorldTerrainHeightFieldMetadata,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, GraphResourceKey, PooledTextureDescriptor, RenderInput, RenderReport, Renderer,
        SubmissionPassContext, SubmissionPassPlan, WgpuImageOutput, WgpuRenderError,
        post_process::HdrSettings,
    },
};
use nara_render_data::RenderLayers;
use nara_render_host::write_rgba8_png;
use nara_scene::{
    EnvironmentFrame3d, EnvironmentHistory3d, WorldOriginOffset3d, WorldWind3d,
    spatial::{
        ChildOf, FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt, SpatialPlugin, Transform,
    },
};
use nara_vfx_3d::{
    GpuParticleAtlas3d, GpuParticleEmitter3d, GpuParticleMesh3d, GpuParticlePlayback,
    GpuParticleRenderer3d, GpuParticleSpawnShape3d, GpuParticleWorldInteraction3d,
    Vfx3dSimulationPlugin,
};

use crate::common::{pass_with_vfx, read_image};

const WIDTH: u32 = 864;
const HEIGHT: u32 = 576;
const BOUNDS: WorldFieldBounds3d = WorldFieldBounds3d {
    min_xz: [-9.0, -4.0],
    extent_xz: [18.0, 8.0],
    height_origin_y: 0.0,
};

#[derive(Clone, Copy)]
enum Field {
    Terrain,
    River,
    Accumulation,
}

impl Field {
    fn key(self) -> GraphResourceKey {
        match self {
            Self::Terrain => WorldFieldShared::TERRAIN_HEIGHT,
            Self::River => WorldFieldShared::HYDROLOGY,
            Self::Accumulation => WorldFieldShared::ACCUMULATION,
        }
    }

    fn texels(self) -> [[u16; 4]; 2] {
        // 16-bit float encodings. Terrain has two elevation steps. The river flows
        // diagonally, and the frozen side deliberately advertises the same current.
        match self {
            Self::Terrain => [[0, 0, 0, 0x3c00], [0x3800, 0, 0, 0x3c00]],
            Self::River => [
                [0x3400, 0x4000, 0x3800, 0],
                [0x3400, 0x4000, 0x3800, 0x3400],
            ],
            Self::Accumulation => [[0; 4], [0x3c00, 0, 0, 0]],
        }
    }
}

impl RenderFeature3d for Field {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
    }

    fn plan_pre_visibility(
        &self,
        plan: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        plan.write_texture(
            self.key(),
            PooledTextureDescriptor {
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_dimension: Some(match self {
                    Self::Accumulation => wgpu::TextureViewDimension::D2Array,
                    _ => wgpu::TextureViewDimension::D2,
                }),
                ..PooledTextureDescriptor::target(
                    Extent2d::new(2, 1).unwrap(),
                    wgpu::TextureFormat::Rgba16Float,
                )
            },
        )
    }

    fn record_pre_visibility(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let texels = self.texels();
        let src = gpu.upload_buffer(
            "neutral particle field",
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::bytes_of(&texels),
        )?;
        let dst = gpu.write(self.key())?.texture.unwrap().clone();
        gpu.encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &src,
                layout: wgpu::TexelCopyBufferLayout::default(),
            },
            dst.as_image_copy(),
            dst.size(),
        );
        gpu.publish_write(self.key(), &[0])
    }
}

struct FieldMetadata(Field, RenderLayers);

#[derive(Default)]
struct RebasedTerrainMetadata([f64; 3]);

impl RenderFeature3d for RebasedTerrainMetadata {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn extract(&mut self, world: &nara_ecs::World, _: &[&nara_render_core::RenderFramePacket]) {
        self.0 = world.resource::<WorldOriginOffset3d>().accumulated_offset;
    }

    fn publish_view_metadata(&self, _: &ExtractedView, metadata: &mut ViewMetadata) {
        let bounds = WorldFieldBounds3d {
            min_xz: [-0.5 + self.0[0], -0.5 + self.0[2]],
            extent_xz: [1.0, 1.0],
            height_origin_y: self.0[1],
        };
        metadata.insert(WorldTerrainHeightFieldMetadata {
            bounds,
            render_layers: RenderLayers::ALL,
        });
        metadata.insert(WorldAccumulationFieldMetadata {
            cascades: [bounds; 3],
            cascade_count: 1,
            render_layers: RenderLayers::ALL,
        });
    }
}

impl RenderFeature3d for FieldMetadata {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn publish_view_metadata(&self, _view: &ExtractedView, metadata: &mut ViewMetadata) {
        match self.0 {
            Field::Terrain => {
                metadata.insert(WorldTerrainHeightFieldMetadata {
                    bounds: BOUNDS,
                    render_layers: self.1,
                });
            }
            Field::River => {
                metadata.insert(WorldHydrologyFieldMetadata {
                    bounds: BOUNDS,
                    render_layers: self.1,
                });
            }
            Field::Accumulation => {
                metadata.insert(WorldAccumulationFieldMetadata {
                    cascades: [BOUNDS; 3],
                    cascade_count: 1,
                    render_layers: self.1,
                });
            }
        }
    }
}

struct Probe {
    app: App,
    gpu: GpuContext,
    renderer: Renderer,
    camera: Entity,
    generation: RenderFrameSourceGeneration,
    view: RenderViewId,
    image: RenderImagePacket,
    leaf: GpuParticleMesh3d,
    wind: Option<EnvironmentHistory3d>,
}

impl Probe {
    fn new(samples: MsaaSamples, fields: &[Field], wind: Option<WorldWind3d>) -> Self {
        let fields: Vec<_> = fields
            .iter()
            .map(|&field| FieldMetadata(field, RenderLayers::ALL))
            .collect();
        Self::with_field_layers(samples, fields, wind)
    }

    fn with_field_layers(
        samples: MsaaSamples,
        fields: Vec<FieldMetadata>,
        wind: Option<WorldWind3d>,
    ) -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let adapter = gpu.adapter().get_info();
        assert_eq!(
            adapter.backend,
            if cfg!(target_os = "macos") {
                wgpu::Backend::Metal
            } else {
                wgpu::Backend::Vulkan
            }
        );
        println!(
            "Mesh particle readback on {} ({:?}), {samples:?}",
            adapter.name, adapter.backend
        );
        let mut app = App::new();
        app.add_plugins((AssetPlugin, SpatialPlugin, Vfx3dSimulationPlugin))
            .unwrap();
        let wind = wind.map(|wind| {
            EnvironmentHistory3d::new(EnvironmentFrame3d {
                wind,
                ..Default::default()
            })
        });
        let world = app.world_mut().unwrap();
        let camera = world
            .spawn((
                Camera {
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: samples,
                            ..Default::default()
                        },
                    ),

                    ..Camera::pbr_3d()
                },
                HdrSettings::linear(),
            ))
            .id();
        world.spawn(AmbientLight {
            intensity: 0.56,
            ..Default::default()
        });
        world.spawn((
            DirectionalLight {
                color: Color::rgb(1.0, 0.88, 0.68),
                intensity: 1.1,
                ..Default::default()
            },
            Transform::from_rotation(Quat::from_rotation_x(-1.0) * Quat::from_rotation_y(-0.45)),
        ));
        let handle = allocate_anonymous_handle::<MeshAsset>().unwrap();
        world
            .resource_mut::<Assets<MeshAsset>>()
            .insert(handle, leaf_mesh());
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = pass_with_vfx();
        for field in fields {
            pass.register_feature(field.0);
            pass.register_feature(field);
        }
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        Self {
            app,
            gpu,
            renderer,
            camera,
            wind,
            leaf: GpuParticleMesh3d(AssetSlot::handle(handle)),
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            view: RenderViewId::try_acquire().unwrap(),
            image: RenderImagePacket::new(
                RenderImage2d::allocate_handle().unwrap(),
                Extent2d::new(WIDTH, HEIGHT).unwrap(),
            )
            .unwrap()
            .with_post_process_mode(PostProcessMode::Disabled),
        }
    }

    fn emitter(&mut self, origin: Vec3, settings: GpuParticleEmitter3d) -> Entity {
        self.app
            .world_mut()
            .unwrap()
            .spawn((
                settings,
                self.leaf.clone(),
                Transform::from_translation(origin),
            ))
            .id()
    }

    fn surface(&mut self, x: [f32; 2], y: f32, z: [f32; 2], color: Color) {
        let [x0, x1] = x;
        let [z0, z1] = z;
        self.app.world_mut().unwrap().spawn((
            Mesh3d::from_mesh(
                MeshAsset::new(
                    [
                        Vec3::new(x0, y, z0),
                        Vec3::new(x0, y, z1),
                        Vec3::new(x1, y, z1),
                        Vec3::new(x1, y, z0),
                    ]
                    .to_vec(),
                    vec![0, 1, 2, 0, 2, 3],
                    MeshAttributes::default(),
                )
                .unwrap(),
            ),
            StandardMaterial::unlit(color),
        ));
    }

    fn render(&mut self, frame: u64, focus: f32) -> (WgpuImageOutput, RenderReport) {
        let dt = Duration::from_millis(50);
        if let Some(wind) = &mut self.wind {
            wind.advance(dt.as_secs_f64());
            self.app.world_mut().unwrap().insert_resource(*wind);
        }
        self.app.update_with_delta(dt).unwrap();
        let extent = self.image.extent();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: self
                .app
                .world()
                .get::<Camera>(self.camera)
                .unwrap()
                .render_layers
                .mask(),
            id: self.view,
            camera_entity: self.camera,
            target: RenderTarget::Image(self.image.image()),
            viewport,
            mapping: projection()
                .view_mapping(camera(focus), viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::rgb(0.026, 0.047, 0.054)),
        });
        views.set_world_origin_offset(
            self.app
                .world()
                .resource::<WorldOriginOffset3d>()
                .accumulated_offset,
        );
        let packet = build_image_render_frame_packet(self.generation, frame, &views, self.image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(self.app.world(), packet);
        let (output, report) = self
            .renderer
            .render_to_image(self.app.world(), &input)
            .unwrap();
        self.gpu
            .device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(report.submission.clone()),
                timeout: Some(Duration::from_secs(20)),
            })
            .unwrap();
        self.gpu.poll().unwrap();
        (output, report)
    }
}

fn camera(focus: f32) -> Mat4 {
    look_at_mat4(
        Vec3::new(focus, 6.8, 9.0),
        Vec3::new(focus, 0.8, 0.0),
        Vec3::Y,
    )
    .inverse()
}

fn projection() -> CameraProjection {
    CameraProjection::Orthographic {
        zoom: 1.0,
        height: 6.5,
        near: 0.01,
        far: 40.0,
    }
}

fn pixel(world: Vec3, focus: f32) -> Vec2 {
    let extent = Extent2d::new(WIDTH, HEIGHT).unwrap();
    let mapping = projection()
        .view_mapping(camera(focus), ViewportRect::from_extent(extent).unwrap())
        .unwrap();
    let ndc = mapping.world_to_clip_matrix().project_point3(world);
    (ndc.truncate() * Vec2::new(0.5, -0.5) + Vec2::splat(0.5))
        * Vec2::new(WIDTH as f32, HEIGHT as f32)
}

fn leaf_mesh() -> MeshAsset {
    let positions = vec![
        Vec3::new(0.0, 0.03, 0.55),
        Vec3::new(-0.32, 0.04, 0.15),
        Vec3::new(-0.36, 0.09, -0.16),
        Vec3::new(-0.16, 0.10, -0.38),
        Vec3::new(0.03, 0.17, -0.59),
        Vec3::new(0.27, 0.08, -0.23),
        Vec3::new(0.34, 0.04, 0.01),
        Vec3::new(0.20, 0.03, 0.21),
        Vec3::new(0.02, 0.17, 0.0),
    ];
    let mesh = MeshAsset::new(
        positions,
        (0..8)
            .flat_map(|i| [8, (i + 1) % 8, i])
            .collect::<Vec<u32>>(),
        MeshAttributes {
            colors: Some(vec![
                Vec4::new(0.85, 0.64, 0.60, 1.0),
                Vec4::ONE,
                Vec4::splat(0.82),
                Vec4::ONE,
                Vec4::new(0.70, 0.78, 0.70, 1.0),
                Vec4::ONE,
                Vec4::splat(0.85),
                Vec4::ONE,
                Vec4::new(1.0, 0.93, 0.78, 1.0),
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    MeshBuilder3d::from_mesh(&mesh).unwrap().build().unwrap()
}

fn particles(color: Color) -> GpuParticleEmitter3d {
    GpuParticleEmitter3d {
        renderer: GpuParticleRenderer3d::Mesh,
        max_particles: 512,
        initial_burst: 144,
        one_shot: true,
        spawn_shape: GpuParticleSpawnShape3d::Box {
            half_extents: Vec3::new(0.70, 0.26, 0.73),
        },
        lifetime_range: Vec2::splat(4.0),
        initial_velocity: Vec3::ZERO,
        velocity_spread: Vec3::splat(0.08),
        gravity: -Vec3::Y * 10.0,
        drag: 0.0,
        start_size: 0.17,
        end_size: 0.17,
        mesh_scale: Vec3::new(1.15, 0.75, 0.88),
        start_color: color,
        end_color: color,
        angular_velocity_min: Vec3::new(-8.0, -5.0, -8.0),
        angular_velocity_max: Vec3::new(8.0, 5.0, 8.0),
        soft_depth: 0.0,
        ..Default::default()
    }
}

fn color_stats(pixels: &[[u8; 4]], orange: bool) -> (Vec2, u32) {
    let mut count = 0u32;
    let mut sum = Vec2::ZERO;
    for (index, &[r, g, b, _]) in pixels.iter().enumerate() {
        let r = u16::from(r);
        let g = u16::from(g);
        let b = u16::from(b);
        let selected = if orange {
            r > 142 && r > 2 * b && r > g + 34
        } else {
            g > 145 && g > r + 42 && g > b + 36
        };
        if selected {
            count += 1;
            sum += Vec2::new((index as u32 % WIDTH) as f32, (index as u32 / WIDTH) as f32);
        }
    }
    (sum / count.max(1) as f32, count)
}

fn color_center(pixels: &[[u8; 4]], orange: bool) -> Vec2 {
    let (center, count) = color_stats(pixels, orange);
    assert!(
        count > 100,
        "expected visible {} particles, found {count} pixels",
        if orange { "orange" } else { "green" }
    );
    center
}

fn save(name: &str, pixels: &[[u8; 4]]) {
    if let Some(directory) = std::env::var_os("NARA_PARTICLE_ARTIFACT_DIR") {
        let path = PathBuf::from(directory).join(name);
        write_rgba8_png(path, WIDTH, HEIGHT, bytemuck::cast_slice(pixels)).unwrap();
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn exempt_particles_sample_current_world_fields_with_a_retained_collision_camera() {
    for camera_exempt in [false, true] {
        let mut probe = Probe::new(MsaaSamples::Off, &[], None);
        let mut pass = pass_with_vfx();
        pass.register_feature(Field::Terrain);
        pass.register_feature(Field::Accumulation);
        pass.register_feature(RebasedTerrainMetadata::default());
        probe
            .renderer
            .passes_mut()
            .remove_view_pass(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        probe
            .renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let emitter = probe.emitter(
            Vec3::new(0.25, 0.2, 0.0),
            GpuParticleEmitter3d {
                max_particles: 8,
                initial_burst: 1,
                spawn_rate: 0.0,
                lifetime_range: Vec2::splat(60.0),
                initial_velocity: Vec3::ZERO,
                velocity_spread: Vec3::ZERO,
                gravity: Vec3::ZERO,
                drag: 0.0,
                start_size: 0.4,
                end_size: 0.4,
                start_color: Color::rgb(0.0, 1.0, 0.0),
                end_color: Color::rgb(0.0, 1.0, 0.0),
                collision_camera: Some(probe.camera),
                soft_depth: 0.0,
                world_interaction: GpuParticleWorldInteraction3d {
                    collide_terrain_field: true,
                    settle_lifetime_seconds: 60.0,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let world = probe.app.world_mut().unwrap();
        let relay = world.spawn(OriginExempt).id();
        world.entity_mut(emitter).insert(ChildOf(relay));
        if camera_exempt {
            world.entity_mut(probe.camera).insert(ChildOf(relay));
        }
        world
            .resource_mut::<FloatingOriginSettings3d>()
            .rebase_threshold = 0.0625;
        let anchor = world.spawn(FloatingOrigin3d).id();
        for frame in 0..=7 {
            if matches!(frame, 2..=4) {
                let world = probe.app.world_mut().unwrap();
                world
                    .get_mut::<GpuParticlePlayback>(emitter)
                    .unwrap()
                    .pause();
                world.get_mut::<Transform>(anchor).unwrap().translation =
                    Vec3::new(0.375, 2.0, 0.25);
            }
            if frame == 5 {
                let world = probe.app.world_mut().unwrap();
                world.get_mut::<Transform>(emitter).unwrap().translation =
                    Vec3::new(-0.25, -0.1, 0.0);
                let mut playback = world.get_mut::<GpuParticlePlayback>(emitter).unwrap();
                playback.play();
                playback.burst(1);
            }
            let (output, _) = probe.render(frame, 0.0);
            if frame >= 1 {
                let pixels = read_image(&probe.gpu, &output);
                let positions = if frame >= 6 {
                    vec![Vec3::new(0.25, 0.542, 0.0), Vec3::new(-0.25, 0.002, 0.0)]
                } else {
                    vec![Vec3::new(0.25, 0.542, 0.0)]
                };
                for position in positions {
                    let screen = pixel(position, 0.0);
                    let [red, green, blue, _] =
                        pixels[(screen.y as u32 * WIDTH + screen.x as u32) as usize];
                    assert!(
                        green > 200 && red < 20 && blue < 20,
                        "camera exempt={camera_exempt}, frame {frame}, {position:?}: {red},{green},{blue}"
                    );
                }
                if frame == 7 {
                    save(
                        &format!("exempt-particle-fields-{camera_exempt}.png"),
                        &pixels,
                    );
                }
            }
        }
        assert_eq!(
            probe
                .app
                .world()
                .resource::<WorldOriginOffset3d>()
                .generation,
            3
        );
        probe.renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mesh_particles_tumble_and_settle_on_and_off_screen_without_steady_allocations() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut probe = Probe::new(
            samples,
            &[Field::Terrain],
            Some(WorldWind3d {
                direction: Vec2::X,
                speed: 2.0,
                ..Default::default()
            }),
        );
        probe.surface(
            [-9.0, 0.0],
            0.0,
            [-4.0, 4.0],
            Color::rgb(0.085, 0.13, 0.113),
        );
        probe.surface(
            [0.0, 9.0],
            0.5,
            [-4.0, 4.0],
            Color::rgb(0.125, 0.173, 0.124),
        );
        let mut settings = particles(Color::rgb(1.0, 0.27, 0.064));
        settings.wind_influence = 0.35;
        settings.aerodynamic_drag = 0.4;
        settings.flutter_lift = 1.1;
        settings.curl_turbulence_strength = 1.8;
        settings.curl_turbulence_scale = 0.9;
        settings.world_interaction.collide_terrain_field = true;
        let near = Vec3::new(-3.0, 2.6, 0.3);
        let far = Vec3::new(4.1, 2.7, -0.4);
        probe.emitter(near, settings);
        let green = Color::rgb(0.24, 0.96, 0.048);
        probe.emitter(
            far,
            GpuParticleEmitter3d {
                start_color: green,
                end_color: green,
                ..settings
            },
        );
        let ivory = Color::rgba(0.90, 0.81, 0.65, 0.45);
        probe.emitter(
            Vec3::new(-1.45, 3.0, -0.35),
            GpuParticleEmitter3d {
                max_particles: 16_384,
                initial_burst: 16_384,
                start_size: 0.035,
                end_size: 0.035,
                start_color: ivory,
                end_color: ivory,
                spawn_shape: GpuParticleSpawnShape3d::Box {
                    half_extents: Vec3::new(1.9, 0.9, 1.25),
                },
                ..settings
            },
        );
        let violet = Color::rgb(0.59, 0.02, 1.0);
        probe.emitter(
            Vec3::new(-5.9, 2.7, 0.8),
            GpuParticleEmitter3d {
                max_particles: 1,
                initial_burst: 1,
                spawn_shape: GpuParticleSpawnShape3d::Point,
                start_size: 0.66,
                end_size: 0.66,
                start_color: violet,
                end_color: violet,
                angular_velocity_min: Vec3::X * 4.0,
                angular_velocity_max: Vec3::X * 4.0,
                ..settings
            },
        );
        let count_tumbling_leaf = |pixels: &[[u8; 4]]| {
            pixels
                .iter()
                .filter(|&&[r, g, b, _]| {
                    b > 140 && r > g.saturating_add(48) && b > r.saturating_add(12)
                })
                .count()
        };
        let mut initial_area = 0;
        let mut airborne = Vec2::ZERO;
        for frame in 0..=30 {
            let focus = if frame < 28 { -4.0 } else { 0.6 };
            let (output, report) = probe.render(frame, focus);
            if (20..28).contains(&frame) {
                assert_eq!(
                    report.work.created_buffer_calls, 0,
                    "{samples:?}, frame {frame}"
                );
                assert_eq!(
                    report.work.created_texture_calls, 0,
                    "{samples:?}, frame {frame}"
                );
                assert_eq!(
                    report.work.created_geometry_bind_group_calls, 0,
                    "{samples:?}, frame {frame}: {:?}",
                    report.work,
                );
                if frame == 27 {
                    println!(
                        "{samples:?}: eight steady frames with zero buffer, texture or particle bind-group creations; stock frame bind groups: {}",
                        report.work.total_bind_group_calls()
                    );
                }
            }
            if frame == 0 {
                initial_area = count_tumbling_leaf(&read_image(&probe.gpu, &output));
                assert!(
                    initial_area > 200,
                    "initial projected mesh area: {initial_area}"
                );
            }
            if frame == 5 {
                assert!(pixel(far, focus).x > WIDTH as f32);
                let pixels = read_image(&probe.gpu, &output);
                airborne = color_center(&pixels, true);
                let area = count_tumbling_leaf(&pixels);
                assert!(
                    area > initial_area * 3 / 2,
                    "tumbling changed the projected mesh area from {initial_area} to {area}"
                );
            }
            if frame == 27 {
                let settled = color_center(&read_image(&probe.gpu, &output), true);
                assert!(
                    settled.y > airborne.y + 95.0 && settled.x > airborne.x + 4.0,
                    "{airborne} -> {settled}"
                );
                let surface = pixel(near.with_y(0.0), focus);
                assert!(
                    (settled.y - surface.y).abs() < 22.0,
                    "on-screen contact: {settled}, surface: {surface}"
                );
            }
            if frame == 30 {
                let pixels = read_image(&probe.gpu, &output);
                let settled = color_center(&pixels, false);
                let expected = pixel(far.with_y(0.5), focus);
                assert!(
                    (settled.y - expected.y).abs() < 22.0 && settled.distance(expected) < 42.0,
                    "off-screen contact: {settled}, expected: {expected}"
                );
                if samples == MsaaSamples::X4 {
                    save("mesh_particles_terrain.png", &pixels);
                }
            }
        }
        probe.renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mesh_particles_drift_on_water_and_stay_put_on_ice() {
    let mut probe = Probe::new(MsaaSamples::X4, &[Field::River], None);
    probe.surface(
        [-9.0, 0.0],
        0.24,
        [-4.0, 4.0],
        Color::rgb(0.019, 0.18, 0.26),
    );
    let ice_surface = 0.25 + 0.25 * WorldFieldShared::ICE_FREEBOARD_RATIO;
    probe.surface(
        [0.0, 9.0],
        ice_surface,
        [-4.0, 4.0],
        Color::rgb(0.13, 0.31, 0.37),
    );
    for z in [-2.2, -1.0, 0.2, 1.4, 2.6] {
        probe.surface(
            [-8.0, -0.35],
            0.241,
            [z, z + 0.018],
            Color::rgb(0.029, 0.23, 0.29),
        );
    }
    let orange = particles(Color::rgb(1.0, 0.27, 0.064));
    let settings = GpuParticleEmitter3d {
        world_interaction: GpuParticleWorldInteraction3d {
            float_on_hydrology: true,
            flow_drag: 10.0,
            ice_thickness_threshold: 0.125,
            ..Default::default()
        },
        ..orange
    };
    let green = Color::rgb(0.24, 0.96, 0.048);
    let river = Vec3::new(-3.4, 2.3, -0.5);
    let ice = Vec3::new(2.1, 2.3, 0.2);
    probe.emitter(river, settings);
    probe.emitter(
        ice,
        GpuParticleEmitter3d {
            start_color: green,
            end_color: green,
            ..settings
        },
    );
    let mut upstream = Vec2::ZERO;
    let mut frozen = Vec2::ZERO;
    for frame in 0..=32 {
        let (output, _) = probe.render(frame, 0.0);
        if frame == 16 || frame == 32 {
            let pixels = read_image(&probe.gpu, &output);
            let drifting = color_center(&pixels, true);
            let resting = color_center(&pixels, false);
            if frame == 16 {
                upstream = drifting;
                frozen = resting;
                assert!(upstream.distance(pixel(river.with_y(0.25), 0.0)) < 32.0);
                assert!(
                    frozen.distance(pixel(ice.with_y(ice_surface), 0.0)) < 10.0,
                    "{frozen:?}"
                );
            } else {
                let expected_flow = pixel(Vec3::new(1.6, 0.0, 0.4), 0.0) - pixel(Vec3::ZERO, 0.0);
                assert!(
                    (drifting - upstream).distance(expected_flow) < 15.0,
                    "{upstream} -> {drifting}; expected {expected_flow}"
                );
                assert!(resting.distance(frozen) < 1.0, "{frozen} -> {resting}");
                save("mesh_particles_river_float.png", &pixels);
            }
        }
    }
    probe.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn warm_terrain_melts_settled_particles_faster_than_snow_covered_terrain() {
    let mut probe = Probe::new(
        MsaaSamples::Off,
        &[Field::Terrain, Field::Accumulation],
        None,
    );
    probe.wind = Some(EnvironmentHistory3d::new(EnvironmentFrame3d {
        temperature_c: 24.0,
        ..Default::default()
    }));
    let orange = Color::rgb(1.0, 0.27, 0.064);
    let green = Color::rgb(0.24, 0.96, 0.048);
    for (x, color) in [(-2.0, orange), (2.0, green)] {
        probe.emitter(
            Vec3::new(x, 1.5, 0.0),
            GpuParticleEmitter3d {
                world_interaction: GpuParticleWorldInteraction3d {
                    collide_terrain_field: true,
                    settle_lifetime_seconds: 1.4,
                    melt_on_warm_surface: true,
                    ..Default::default()
                },
                ..particles(color)
            },
        );
    }
    for frame in 0..=43 {
        let (output, _) = probe.render(frame, 0.0);
        if matches!(frame, 5 | 20 | 43) {
            let pixels = read_image(&probe.gpu, &output);
            assert_eq!(color_stats(&pixels, true).1 > 100, frame == 5);
            assert_eq!(color_stats(&pixels, false).1 > 100, frame != 43);
        }
    }
    probe.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mesh_particles_use_snow_lift_and_only_fields_on_matching_layers() {
    let terrain = RenderLayers::layer(1);
    let snow = RenderLayers::layer(2);
    let mut probe = Probe::with_field_layers(
        MsaaSamples::Off,
        vec![
            FieldMetadata(Field::Terrain, terrain),
            FieldMetadata(Field::Accumulation, snow),
            FieldMetadata(Field::River, RenderLayers::layer(3)),
        ],
        None,
    );
    let matching = RenderLayers::from_bits(terrain.bits() | snow.bits());
    probe
        .app
        .world_mut()
        .unwrap()
        .get_mut::<Camera>(probe.camera)
        .unwrap()
        .render_layers = RenderLayers::from_bits(matching.bits() | RenderLayers::DEFAULT.bits());
    let origin = Vec3::new(2.1, 1.25, 0.0);
    let orange = Color::rgb(1.0, 0.27, 0.064);
    let green = Color::rgb(0.24, 0.96, 0.048);
    let settings = GpuParticleEmitter3d {
        initial_burst: 1,
        spawn_shape: GpuParticleSpawnShape3d::Point,
        velocity_spread: Vec3::ZERO,
        start_size: 0.6,
        end_size: 0.6,
        angular_velocity_min: Vec3::ZERO,
        angular_velocity_max: Vec3::ZERO,
        world_interaction: GpuParticleWorldInteraction3d {
            collide_terrain_field: true,
            float_on_hydrology: true,
            ..Default::default()
        },
        ..particles(orange)
    };
    let snowy = probe.emitter(origin, settings);
    let bare = probe.emitter(
        origin + Vec3::X,
        GpuParticleEmitter3d {
            start_color: green,
            end_color: green,
            ..settings
        },
    );
    let world = probe.app.world_mut().unwrap();
    world.entity_mut(snowy).insert(matching);
    world.entity_mut(bare).insert(terrain);
    let mut measured = Vec2::ZERO;
    for frame in 0..=14 {
        let (output, _) = probe.render(frame, 0.0);
        if frame == 14 {
            let pixels = read_image(&probe.gpu, &output);
            measured = color_center(&pixels, true) - color_center(&pixels, false);
            save("mesh_particles_snow_layers.png", &pixels);
        }
    }
    let expected = pixel(origin.with_y(0.54), 0.0) - pixel((origin + Vec3::X).with_y(0.5), 0.0);
    assert!(
        measured.distance(expected) < 0.8,
        "{measured:?} vs {expected:?}"
    );
    probe.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mesh_particles_draw_only_selected_submesh_index_ranges() {
    let mut probe = Probe::new(MsaaSamples::Off, &[], None);
    let positions = [-1.2, 0.0, 1.2]
        .into_iter()
        .flat_map(|x| {
            [
                Vec3::new(x - 0.35, 0.0, -0.35),
                Vec3::new(x - 0.35, 0.0, 0.35),
                Vec3::new(x + 0.35, 0.0, 0.35),
                Vec3::new(x + 0.35, 0.0, -0.35),
            ]
        })
        .collect();
    let indices = Indices::U16(
        (0..3)
            .flat_map(|part| [0, 1, 2, 0, 2, 3].map(|i| part * 4 + i))
            .collect(),
    );
    let mesh = MeshAsset::from_streams(
        positions,
        indices,
        MeshAttributes::default(),
        MeshTopology::TriangleList,
        vec![
            SubMeshRange {
                first_index: 0,
                index_count: 6,
            },
            SubMeshRange {
                first_index: 12,
                index_count: 6,
            },
        ],
    )
    .unwrap();
    probe.leaf = GpuParticleMesh3d(AssetSlot::inline(Arc::new(mesh)));
    let origin = Vec3::Y;
    probe.emitter(
        origin,
        GpuParticleEmitter3d {
            initial_burst: 1,
            spawn_shape: GpuParticleSpawnShape3d::Point,
            gravity: Vec3::ZERO,
            velocity_spread: Vec3::ZERO,
            angular_velocity_min: Vec3::ZERO,
            angular_velocity_max: Vec3::ZERO,
            start_size: 1.0,
            end_size: 1.0,
            mesh_scale: Vec3::ONE,
            ..particles(Color::rgb(0.24, 0.96, 0.048))
        },
    );
    for frame in 0..=6 {
        let (output, report) = probe.render(frame, 0.0);
        if frame >= 5 {
            assert_eq!(report.work.created_buffer_calls, 0);
            let pixels = read_image(&probe.gpu, &output);
            for (x, visible) in [(-1.2, true), (0.0, false), (1.2, true)] {
                let screen = pixel(origin + Vec3::X * x, 0.0);
                let [red, green, _, _] =
                    pixels[(screen.y as u32 * WIDTH + screen.x as u32) as usize];
                assert_eq!(
                    green > red.saturating_add(40),
                    visible,
                    "{x}: {red}, {green}"
                );
            }
        }
    }
    probe.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn atlas_billboards_animate_with_alpha_coverage_and_missing_world_fields() {
    let mut probe = Probe::new(MsaaSamples::X4, &[], None);
    let image = ImageAsset::new(
        ImageExtent::new(8, 4),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        (0..4)
            .flat_map(|y| {
                (0..8).flat_map(move |x| {
                    if y < 2 && x % 4 < 2 {
                        [0, 0, 0, 0]
                    } else if x < 4 {
                        [255, 0, 0, 255]
                    } else {
                        [0, 255, 0, 255]
                    }
                })
            })
            .collect::<Vec<u8>>(),
    )
    .unwrap();
    let position = Vec3::Y;
    probe.app.world_mut().unwrap().spawn((
        Transform::from_translation(position),
        GpuParticleAtlas3d(AssetSlot::inline(image)),
        GpuParticleEmitter3d {
            renderer: GpuParticleRenderer3d::Atlas {
                columns: 2,
                rows: 1,
                random_frame: false,
                frame_rate: 5.0,
            },
            max_particles: 1,
            initial_burst: 1,
            initial_velocity: Vec3::ZERO,
            velocity_spread: Vec3::ZERO,
            gravity: Vec3::ZERO,
            start_size: 1.0,
            end_size: 1.0,
            start_color: Color::WHITE,
            end_color: Color::WHITE,
            one_shot: true,
            world_interaction: GpuParticleWorldInteraction3d {
                collide_terrain_field: true,
                float_on_hydrology: true,
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    let center = pixel(position, 0.0);
    let at = |pixels: &[[u8; 4]], offset: Vec2| {
        let point = center + offset;
        pixels[(point.y as u32 * WIDTH + point.x as u32) as usize]
    };
    for frame in 0..=9 {
        let (output, _) = probe.render(frame, 0.0);
        if matches!(frame, 0 | 5 | 9) {
            let pixels = read_image(&probe.gpu, &output);
            let painted = at(&pixels, Vec2::splat(28.0));
            let masked = at(&pixels, Vec2::splat(-37.0));
            assert_eq!(
                painted,
                if frame == 5 {
                    [0, 255, 0, 255]
                } else {
                    [255, 0, 0, 255]
                }
            );
            assert_eq!(masked, at(&pixels, Vec2::splat(-50.0)));
        }
    }
    probe.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn view_visibility_particles_excluded_only_from_second_camera() {
    let mut probe = Probe::new(MsaaSamples::Off, &[], None);
    let emitter = probe.emitter(Vec3::ZERO, particles(Color::rgb(1.0, 0.27, 0.064)));
    let other = probe
        .app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            HdrSettings::linear(),
            nara_render_3d::CameraEntityExclusions3d([emitter].into()),
        ))
        .id();
    probe
        .app
        .update_with_delta(Duration::from_millis(50))
        .unwrap();
    let mut views = ExtractedViews::default();
    for (i, camera_entity) in [probe.camera, other].into_iter().enumerate() {
        let viewport = ViewportRect::new(i as u32 * WIDTH / 2, 0, WIDTH / 2, HEIGHT).unwrap();
        views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            target: RenderTarget::Image(probe.image.image()),
            order: i as i32,
            viewport,
            mapping: projection()
                .view_mapping(camera(0.0), viewport)
                .unwrap()
                .into(),
            load: if i == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
        });
    }
    let packet = build_image_render_frame_packet(probe.generation, 1, &views, probe.image)
        .unwrap()
        .unwrap();
    let world = probe.app.world();
    let (output, _) = probe
        .renderer
        .render_to_image(world, &RenderInput::capture(world, packet))
        .unwrap();
    let pixels = crate::common::read_image(&probe.gpu, &output);
    let mut count = [0; 2];
    for (i, p) in pixels.iter().enumerate() {
        if p[0] > 60 {
            count[i % WIDTH as usize / (WIDTH as usize / 2)] += 1;
        }
    }
    assert!(count[0] > 10 && count[1] == 0, "{count:?}");
}
