use nara_asset::{AssetServer, Assets, model::MeshAsset};
use nara_core::Color;
use nara_world_3d::{ProceduralTree3d, TreeGenerationError, TreeParams, TreePreset};

#[test]
fn every_preset_generates_deterministic_bark_and_canopy_at_three_resolutions() {
    for preset in [
        TreePreset::Oak,
        TreePreset::Pine,
        TreePreset::Ash,
        TreePreset::Aspen,
        TreePreset::Sakura,
    ] {
        let params = TreeParams::from_preset(preset, 42);
        let first = ProceduralTree3d::generate(&params).unwrap();
        let second = ProceduralTree3d::generate(&params).unwrap();
        assert_eq!(first.bark, second.bark, "{preset:?} bark");
        assert_eq!(first.canopy, second.canopy, "{preset:?} canopy");
        for lods in [&first.bark, &first.canopy] {
            let [near, middle, far] = lods.each_ref().map(|mesh| mesh.indices().len() / 3);
            assert!(near > middle && middle > far && far > 0, "{preset:?}");
            for mesh in lods {
                let normal = mesh.attributes().normals.as_ref().unwrap();
                let tangent = mesh.attributes().tangents.as_ref().unwrap();
                let uv = mesh.attributes().tex_coords_0.as_ref().unwrap();
                for (index, position) in mesh.positions().iter().enumerate() {
                    assert!(position.is_finite() && mesh.bounds().contains(*position));
                    assert!(
                        normal[index].is_normalized() && tangent[index].truncate().is_normalized()
                    );
                    assert!(normal[index].dot(tangent[index].truncate()).abs() < 0.0001);
                    assert!(uv[index].is_finite());
                }
                assert_triangles_have_area(mesh);
            }
        }

        for mesh in &first.canopy {
            let uv = mesh.attributes().tex_coords_0.as_ref().unwrap();
            let tangents = mesh.attributes().tangents.as_ref().unwrap();
            let mut underside = false;
            for triangle in triangles(mesh) {
                let [a, b, c] = triangle.map(|index| uv[index]);
                let handedness = (b - a).perp_dot(c - a).signum();
                underside |= handedness < 0.0;
                for index in triangle {
                    assert_eq!(tangents[index].w, handedness, "{preset:?}");
                }
            }
            assert!(underside);
        }

        let another_seed = ProceduralTree3d::generate(&TreeParams { seed: 43, ..params }).unwrap();
        assert_ne!(first.canopy[0], another_seed.canopy[0], "{preset:?}");
    }
}

fn triangles(mesh: &MeshAsset) -> impl Iterator<Item = [usize; 3]> + '_ {
    let mut indices = mesh.indices().iter();
    std::iter::from_fn(move || {
        Some([
            indices.next()? as usize,
            indices.next()? as usize,
            indices.next()? as usize,
        ])
    })
}

fn assert_triangles_have_area(mesh: &MeshAsset) {
    for (index, triangle) in triangles(mesh).enumerate() {
        let [a, b, c] = triangle.map(|vertex| mesh.positions()[vertex]);
        assert!(
            (b - a).cross(c - a).length_squared() > 0.0,
            "triangle {index}"
        );
    }
}

#[test]
fn tall_thin_oak_keeps_only_non_degenerate_triangles() {
    let tree = ProceduralTree3d::generate(&TreeParams {
        height: 128.0,
        trunk_radius: 0.01,
        trunk_taper: 0.98,
        branch_count: 32,
        branch_levels: 3,
        gnarliness: 1.0,
        ..TreeParams::from_preset(TreePreset::Oak, 0)
    })
    .unwrap();
    for lods in [&tree.bark, &tree.canopy] {
        let [near, middle, far] = lods.each_ref().map(|mesh| mesh.indices().len());
        assert!(near > middle && middle > far && far > 0);
        for mesh in lods {
            assert_triangles_have_area(mesh);
        }
    }
}

#[test]
fn rejects_invalid_tree_parameters_and_preserves_lod_order_at_minimal_detail() {
    let oak = TreeParams::from_preset(TreePreset::Oak, 42);
    for invalid in [
        TreeParams {
            height: f32::NAN,
            ..oak.clone()
        },
        TreeParams {
            trunk_radius: 0.0,
            ..oak.clone()
        },
        TreeParams {
            trunk_taper: 1.0,
            ..oak.clone()
        },
        TreeParams {
            branch_levels: 4,
            ..oak.clone()
        },
        TreeParams {
            branch_count: 0,
            ..oak.clone()
        },
        TreeParams {
            branch_angle_deg: -1.0,
            ..oak.clone()
        },
        TreeParams {
            gnarliness: f32::INFINITY,
            ..oak.clone()
        },
        TreeParams {
            canopy_density: 1.1,
            ..oak.clone()
        },
        TreeParams {
            leaf_cluster_size: 0.0,
            ..oak.clone()
        },
        TreeParams {
            leaf_tip_color: Color::rgb(f32::NAN, 0.0, 0.0),
            ..oak.clone()
        },
    ] {
        assert!(matches!(
            ProceduralTree3d::generate(&invalid),
            Err(TreeGenerationError::InvalidParameter { .. })
        ));
    }
    let sparse = ProceduralTree3d::generate(&TreeParams {
        branch_levels: 1,
        branch_count: 1,
        canopy_density: 0.02,
        ..oak
    })
    .unwrap();
    for lods in [&sparse.bark, &sparse.canopy] {
        let [near, middle, far] = lods.each_ref().map(|mesh| mesh.indices().len());
        assert!(near > middle && middle > far && far > 0);
    }
}

#[test]
fn lod_groups_resolve_their_generated_meshes_through_the_asset_server() {
    let oak = TreeParams::from_preset(TreePreset::Oak, 42);
    let tree = ProceduralTree3d::generate(&oak).unwrap();
    let mut server = AssetServer::default();
    let mut meshes = Assets::default();
    tree.register_lod_meshes(&mut server, &mut meshes).unwrap();
    let (bark, canopy) = tree.to_lod_groups([0.4, 0.15, 0.0]).unwrap();
    assert_eq!(bark.levels.len(), 3);
    assert_eq!(canopy.levels.len(), 3);
    for (group, source) in [(&bark, &tree.bark), (&canopy, &tree.canopy)] {
        assert!(group.levels[0].max_distance.unwrap() < group.levels[1].max_distance.unwrap());
        assert_eq!(group.levels[2].max_distance, None);
        for (level, mesh) in group.levels.iter().zip(source) {
            let handle = server.resolve_product(level.mesh).unwrap();
            assert_eq!(meshes.get(handle), Some(mesh.as_ref()));
        }
    }
    let regenerated = ProceduralTree3d::generate(&oak).unwrap();
    assert_eq!(
        regenerated.to_lod_groups([0.4, 0.15, 0.0]).unwrap(),
        (bark.clone(), canopy)
    );
    let revised = ProceduralTree3d::generate(&TreeParams {
        height: 10.0,
        ..oak
    })
    .unwrap();
    assert_ne!(
        revised.to_lod_groups([0.4, 0.15, 0.0]).unwrap().0.levels[0].mesh,
        bark.levels[0].mesh
    );
}

#[test]
fn lod_groups_reject_invalid_coverage_and_accept_a_finite_far_cutoff() {
    let tree = ProceduralTree3d::generate(&TreeParams::from_preset(TreePreset::Oak, 42)).unwrap();
    for coverage in [
        [0.5, 0.5, 0.0],
        [0.2, 0.5, 0.0],
        [0.5, 0.2, 0.3],
        [0.5, 0.0, 0.0],
        [0.5, 0.2, -0.1],
        [1.1, 0.5, 0.0],
        [f32::INFINITY, 0.2, 0.0],
        [0.5, f32::NAN, 0.0],
        [0.5, 0.2, f32::from_bits(1)],
    ] {
        assert!(
            matches!(
                tree.to_lod_groups(coverage),
                Err(TreeGenerationError::InvalidScreenCoverage)
            ),
            "{coverage:?}"
        );
    }
    let (bark, canopy) = tree.to_lod_groups([1.0, 0.4, 0.1]).unwrap();
    for group in [bark, canopy] {
        let distances: Vec<_> = group
            .levels
            .iter()
            .map(|band| band.max_distance.unwrap())
            .collect();
        assert!(distances.windows(2).all(|pair| pair[0] < pair[1]));
    }
}

#[cfg(not(target_family = "wasm"))]
mod gpu {
    use std::{f32::consts::FRAC_PI_4, sync::Arc, time::Duration};

    use nara_app::VirtualTime;
    use nara_core::{Color, Vec2, Vec3};
    use nara_ecs::{Entity, World};
    use nara_render_3d::{
        AmbientLight, Camera3d, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples, Projection3d,
    };
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
        RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp,
        ViewportRect,
        gpu::{GpuContext, RenderReport, Renderer, WgpuImageOutput, post_process::HdrSettings},
    };
    use nara_render_data::RenderLayers;
    use nara_scene::spatial::{GlobalTransform3d, Transform3d};
    use nara_world_3d::{
        FoliageField3d, Heightfield3dAsset, ProceduralTree3d, Terrain3d, TreeParams, TreePreset,
        install_world_3d_features,
    };

    struct Capture {
        gpu: GpuContext,
        renderer: Renderer,
        generation: RenderFrameSourceGeneration,
        next_frame: u64,
        extent: Extent2d,
        stride: u32,
        readback: wgpu::Buffer,
    }

    impl Capture {
        fn new(width: u32, height: u32) -> Self {
            let gpu = GpuContext::request(
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                ),
                None,
            )
            .expect("native WGPU adapter");
            let mut renderer = Renderer::new(gpu.clone());
            let mut pass = Gpu3dPass::default();
            install_world_3d_features(&mut pass);
            renderer
                .passes_mut()
                .register_view_pass(ViewDimension::ThreeD, pass)
                .unwrap();
            let extent = Extent2d::new(width, height).unwrap();
            let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_foliage_tree_test_readback"),
                size: u64::from(stride) * u64::from(height),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            Self {
                gpu,
                renderer,
                generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
                next_frame: 0,
                extent,
                stride,
                readback,
            }
        }

        fn image(&self) -> RenderImagePacket {
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), self.extent).unwrap()
        }

        fn draw(
            &mut self,
            world: &World,
            images: &[RenderImagePacket],
            views: &[ExtractedView],
        ) -> (Vec<Vec<[u8; 4]>>, RenderReport) {
            let mut extracted = ExtractedViews::default();
            for view in views {
                extracted.push(*view);
            }
            let mut builder = RenderFrameBuilder::new(self.generation, self.next_frame, &extracted);
            self.next_frame += 1;
            for &image in images {
                builder.add_image(image);
            }
            let output = self
                .renderer
                .render_frame(world, &builder.build().unwrap(), &[])
                .unwrap();
            let pixels = images
                .iter()
                .map(|image| {
                    self.read_pixels(
                        &output
                            .images
                            .iter()
                            .find(|(packet, _)| packet.image() == image.image())
                            .unwrap()
                            .1,
                    )
                })
                .collect();
            self.renderer.check_errors().unwrap();
            (pixels, output.report)
        }

        fn read_pixels(&self, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
            let mut encoder = self
                .gpu
                .device()
                .create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                output.native_texture().unwrap().as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        bytes_per_row: Some(self.stride),
                        ..Default::default()
                    },
                },
                wgpu::Extent3d {
                    width: self.extent.width,
                    height: self.extent.height,
                    depth_or_array_layers: 1,
                },
            );
            let submission = self.gpu.queue().submit([encoder.finish()]);
            let (send, receive) = std::sync::mpsc::channel();
            let slice = self.readback.slice(..);
            slice.map_async(wgpu::MapMode::Read, move |result| {
                send.send(result).unwrap()
            });
            let timeout = Duration::from_secs(10);
            self.gpu
                .device()
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(timeout),
                })
                .unwrap();
            receive.recv_timeout(timeout).unwrap().unwrap();
            let bytes = slice.get_mapped_range().unwrap();
            let pixels = bytes
                .chunks_exact(self.stride as usize)
                .flat_map(|row| {
                    bytemuck::cast_slice::<u8, [u8; 4]>(&row[..self.extent.width as usize * 4])
                        .iter()
                        .copied()
                })
                .collect();
            drop(bytes);
            self.readback.unmap();
            pixels
        }
    }

    fn scene() -> World {
        let mut world = World::new();
        world.insert_resource(HdrSettings::default());
        world.insert_resource(VirtualTime::default());
        world.spawn((
            AmbientLight {
                color: Color::WHITE,
                intensity: 0.72,
            },
            RenderLayers::ALL,
        ));
        world.spawn((
            DirectionalLight {
                color: Color::rgb(1.0, 0.92, 0.79),
                intensity: 2.0,
                shadows_enabled: false,
            },
            GlobalTransform3d::from_transform(
                Transform3d::looking_at(Vec3::new(3.0, 9.0, 5.0), Vec3::ZERO, Vec3::Y).unwrap(),
            ),
            RenderLayers::ALL,
        ));
        world
    }

    fn view(
        image: RenderImagePacket,
        camera: Entity,
        viewport: ViewportRect,
        eye: Vec3,
        focus: Vec3,
        projection: Projection3d,
    ) -> ExtractedView {
        let pose = Transform3d::looking_at(eye, focus, Vec3::Y).unwrap();
        ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: projection
                .view_mapping(pose.affine().into(), viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::rgb(0.024, 0.032, 0.052)),
        }
    }

    fn orthographic(viewport_height: f32) -> Projection3d {
        Projection3d::Orthographic {
            viewport_height,
            near: 0.1,
            far: 100.0,
        }
    }

    fn green([r, g, b, _]: [u8; 4]) -> bool {
        g > r.saturating_add(13) && g > b.saturating_add(26)
    }

    fn brown([r, g, b, _]: [u8; 4]) -> bool {
        r > g.saturating_add(23) && g > b.saturating_add(9)
    }

    fn rectangle(
        view: &ExtractedView,
        pixels: &[[u8; 4]],
        width: u32,
        a: Vec3,
        b: Vec3,
    ) -> Vec<[u8; 4]> {
        let projection = view.mapping_3d().unwrap().world_to_clip_matrix();
        let pixel = |world| {
            let ndc = projection.project_point3(world);
            Vec2::new(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5)
                * Vec2::new(
                    view.viewport.physical_width as f32,
                    view.viewport.physical_height as f32,
                )
        };
        let start = pixel(a).min(pixel(b)).ceil().as_uvec2();
        let end = pixel(a).max(pixel(b)).floor().as_uvec2();
        (start.y..end.y)
            .flat_map(|y| &pixels[(y * width + start.x) as usize..(y * width + end.x) as usize])
            .copied()
            .collect()
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn grass_follows_elevation_slope_and_splats_and_animates_without_new_resources() {
        let mut capture = Capture::new(384, 256);
        let mut world = scene();
        let size = Vec2::splat(32.0);
        let samples = 65;
        let weights: Vec<_> = (0..samples)
            .flat_map(|z| {
                let weight = if z < 35 {
                    [0, 190, 0, 0]
                } else {
                    [255, 0, 0, 0]
                };
                std::iter::repeat_n(weight, samples)
            })
            .collect();
        let source = Heightfield3dAsset::from_fn(samples, samples, size, 2.0, |x, _| {
            (x + 2.0).clamp(0.0, 1.0) - 0.4
        })
        .unwrap();
        let field = Arc::new(source.clone().with_splat_weights(weights).unwrap());
        let mut terrain = Terrain3d::new(Arc::clone(&field));
        for layer in &mut terrain.layers {
            layer.base_color = Color::rgb(0.33, 0.155, 0.065);
            layer.uv_scale = 0.2;
        }
        let mut grass = FoliageField3d::new(field);
        grass.max_blades = 200_000;
        grass.splat_channel = Some(1);
        // Keep the meadow's blades visible after resolving this wide, low-resolution view.
        grass.spacing = 0.21;
        grass.blade_width = 0.11;
        let transform = Transform3d::from_translation(Vec3::new(0.4, 0.2, 0.0));
        let world_from_local = GlobalTransform3d::from_transform(transform);
        let landscape = world
            .spawn((terrain, grass, transform, world_from_local))
            .id();
        let camera = world.spawn(Camera3d::default()).id();
        let image = capture.image();
        let viewport = ViewportRect::from_extent(capture.extent).unwrap();
        let view = view(
            image,
            camera,
            viewport,
            Vec3::new(0.0, 16.0, 10.0),
            Vec3::new(0.0, 0.7, 0.0),
            orthographic(18.0),
        );

        for samples in [MsaaSamples::Off, MsaaSamples::X4] {
            world.get_mut::<Camera3d>(camera).unwrap().msaa = samples;
            world.resource_mut::<VirtualTime>().elapsed = Duration::ZERO;
            let (mut initial, _) = capture.draw(&world, &[image], &[view]);
            let initial = initial.pop().unwrap();
            save_capture(
                match samples {
                    MsaaSamples::Off => "grass-off",
                    _ => "grass-x4",
                },
                capture.extent,
                &initial,
            );
            let sample = |a, b| {
                rectangle(
                    &view,
                    &initial,
                    384,
                    world_from_local.transform_point(a),
                    world_from_local.transform_point(b),
                )
            };
            let upland = sample(Vec3::new(2.0, 1.2, -8.0), Vec3::new(9.0, 1.2, -2.0));
            let submerged = sample(Vec3::new(-10.0, -0.8, -8.0), Vec3::new(-4.0, -0.8, -2.0));
            let bare = sample(Vec3::new(2.0, 1.2, 3.5), Vec3::new(9.0, 1.2, 7.0));
            let steep = sample(Vec3::new(-1.35, 0.5, -8.0), Vec3::new(-1.10, 1.0, -3.0));
            let lush = upland.iter().copied().filter(|&pixel| green(pixel)).count();
            assert!(
                lush > upland.len() / 16,
                "{samples:?}: {lush} grass pixels out of {}",
                upland.len()
            );
            assert!(upland.iter().copied().filter(|&pixel| brown(pixel)).count() > 300);
            for (label, region) in [
                ("submerged", submerged),
                ("splat mask", bare),
                ("steep", steep),
            ] {
                assert!(!region.is_empty());
                let grass = region.iter().copied().filter(|&pixel| green(pixel)).count();
                assert_eq!(grass, 0, "{samples:?}: grass in {label}");
                assert!(
                    region.iter().copied().filter(|&pixel| brown(pixel)).count() > region.len() / 2
                );
            }

            for frame in 0..8 {
                world.resource_mut::<VirtualTime>().elapsed =
                    Duration::from_millis(160 * (frame + 1));
                let (images, report) = capture.draw(&world, &[image], &[view]);
                assert_eq!(
                    report.work.created_buffer_calls, 0,
                    "{samples:?} frame {frame}: {:?}",
                    report.work
                );
                assert_eq!(
                    report.work.created_texture_calls, 0,
                    "{samples:?} frame {frame}: {:?}",
                    report.work
                );
                if frame == 7 {
                    let changed = initial
                        .iter()
                        .zip(&images[0])
                        .filter(|(a, b)| (green(**a) || green(**b)) && a[1].abs_diff(b[1]) > 12)
                        .count();
                    assert!(
                        changed > 600,
                        "{samples:?}: wind changed {changed} grass pixels"
                    );
                }
            }
        }

        // Replacing the splat revision removes all instances from a previously populated slot.
        world
            .get_mut::<FoliageField3d>(landscape)
            .unwrap()
            .heightfield = Arc::new(source);
        let (images, _) = capture.draw(&world, &[image], &[view]);
        assert!(!images[0].iter().copied().any(green));
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn grass_keeps_distinct_view_buffers_across_split_views_and_destinations() {
        let mut capture = Capture::new(320, 192);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(20.0), 1.0).unwrap());
        let original = FoliageField3d::new(field);
        let mut red_grass = original.clone();
        let rose = Color::rgb(0.65, 0.025, 0.11);
        red_grass.root_color = rose;
        red_grass.tip_color = rose;
        red_grass.dry_tip_color = rose;
        red_grass.subsurface_color = rose;
        let green_layer = RenderLayers::layer(0);
        let red_layer = RenderLayers::layer(1);
        world.spawn((original, green_layer));
        world.spawn((red_grass, red_layer));
        let green_camera = world.spawn((Camera3d::default(), green_layer)).id();
        let red_camera = world.spawn((Camera3d::default(), red_layer)).id();
        let split = capture.image();
        let other = capture.image();
        let mut views = [
            view(
                split,
                green_camera,
                ViewportRect::new(0, 0, 160, 192).unwrap(),
                Vec3::new(0.0, 7.0, 9.0),
                Vec3::ZERO,
                orthographic(11.0),
            ),
            view(
                split,
                red_camera,
                ViewportRect::new(160, 0, 160, 192).unwrap(),
                Vec3::new(2.0, 9.0, 4.0),
                Vec3::ZERO,
                orthographic(11.0),
            ),
            view(
                other,
                green_camera,
                ViewportRect::from_extent(capture.extent).unwrap(),
                Vec3::new(7.0, 10.0, 2.0),
                Vec3::ZERO,
                orthographic(14.0),
            ),
        ];
        views[1].order = 1;
        views[1].load = ViewLoadOp::ClearViewport(views[1].load.clear_color().unwrap());
        let (images, _) = capture.draw(&world, &[split, other], &views);
        let mut grass = 0;
        let mut rose = 0;
        for row in images[0].chunks_exact(320) {
            grass += row[..160]
                .iter()
                .copied()
                .filter(|&pixel| green(pixel))
                .count();
            rose += row[160..]
                .iter()
                .filter(|&&[r, g, b, _]| r > g.saturating_add(45) && r > b.saturating_add(36))
                .count();
        }
        assert!(
            grass > 1_000 && rose > 1_000,
            "split screen green={grass}, red={rose}"
        );
        assert!(
            images[1]
                .iter()
                .copied()
                .filter(|&pixel| green(pixel))
                .count()
                > 1_000
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn grass_roots_follow_the_coarse_clipmap_morph() {
        let mut capture = Capture::new(768, 288);
        let mut world = scene();
        // Ring 2 covers x=24..32 near z=0. At x=28 the source is 4m high, but the
        // vertex is halfway through its morph toward the zero-height next ring.
        let field = Arc::new(
            Heightfield3dAsset::from_fn(129, 129, Vec2::splat(128.0), 1.0, |x, _| {
                if x.rem_euclid(8.0) == 4.0 { 4.0 } else { 0.0 }
            })
            .unwrap(),
        );
        let mut terrain = Terrain3d::new(Arc::clone(&field));
        terrain.ring_grid_resolution = 16;
        terrain.lod_rings = 2;
        for layer in &mut terrain.layers {
            layer.base_color = Color::rgb(0.33, 0.155, 0.065);
        }
        let mut grass = FoliageField3d::new(field);
        grass.min_elevation = 1.18;
        grass.spacing = 0.13;
        grass.blade_width = 0.13;
        grass.wind_strength = 0.0;
        let ground = world.spawn((terrain.clone(), grass)).id();
        let camera = world
            .spawn((
                Camera3d::default(),
                GlobalTransform3d::from_transform(Transform3d::from_translation(Vec3::new(
                    1.25, 24.0, 5.25,
                ))),
            ))
            .id();
        let image = capture.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(capture.extent).unwrap(),
            Vec3::new(1.25, 24.0, 5.25),
            Vec3::new(1.25, 0.0, 1.25),
            orthographic(29.0),
        );
        let grass_count = |pixels: &[[u8; 4]], min_x, max_x| {
            rectangle(
                &view,
                pixels,
                768,
                Vec3::new(min_x, 1.25, -6.0),
                Vec3::new(max_x, 1.25, 6.0),
            )
            .into_iter()
            .filter(|&pixel| green(pixel))
            .count()
        };
        let (paired, _) = capture.draw(&world, &[image], &[view]);
        let raised = grass_count(&paired[0], 26.5, 26.9);
        let below_cutoff = grass_count(&paired[0], 25.4, 26.0);
        assert!(
            raised > 20,
            "grass on the raised clipmap triangle: {raised}"
        );
        assert_eq!(below_cutoff, 0, "grass below the morphed elevation cutoff");

        // Keep the rendered terrain in place and switch the grass to source sampling.
        world.entity_mut(ground).remove::<Terrain3d>();
        world.spawn(terrain);
        let (standalone, _) = capture.draw(&world, &[image], &[view]);
        assert_eq!(grass_count(&standalone[0], 26.5, 26.9), 0);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn saturated_grass_emits_the_same_subset_across_frames_and_views() {
        let mut capture = Capture::new(256, 192);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(16.0), 1.0).unwrap());
        let mut grass = FoliageField3d::new(field);
        grass.max_blades = 32;
        grass.spacing = 0.15;
        grass.blade_width = 0.13;
        let field = world.spawn(grass).id();
        let camera = world.spawn(Camera3d::default()).id();
        let image = capture.image();
        let other = capture.image();
        let viewport = ViewportRect::from_extent(capture.extent).unwrap();
        let pose = [Vec3::new(0.0, 5.0, 8.0), Vec3::new(0.0, 0.8, 0.0)];
        let front = view(
            image,
            camera,
            viewport,
            pose[0],
            pose[1],
            orthographic(11.0),
        );
        let side = view(
            other,
            camera,
            viewport,
            Vec3::new(7.0, 8.0, 1.0),
            Vec3::ZERO,
            orthographic(8.0),
        );
        let (frames, _) = capture.draw(&world, &[image], &[front]);
        let reference = &frames[0];
        let selected = reference
            .iter()
            .copied()
            .filter(|&pixel| green(pixel))
            .count();
        assert!(selected > 75, "only {selected} grass pixels at capacity 32");
        for _ in 0..8 {
            let (frames, _) = capture.draw(&world, &[other, image], &[side, front]);
            assert!(
                frames[1] == *reference,
                "a stationary view selected different blades"
            );
        }
        world.get_mut::<FoliageField3d>(field).unwrap().max_blades = 8_192;
        let (frames, _) = capture.draw(&world, &[image], &[front]);
        let uncapped = frames[0]
            .iter()
            .copied()
            .filter(|&pixel| green(pixel))
            .count();
        assert!(
            uncapped > selected * 4,
            "capacity test needs more than 32 eligible blades"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn centimeter_grass_grid_renders_at_large_world_coordinates() {
        let mut capture = Capture::new(256, 192);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(1.9), 0.5).unwrap());
        let mut grass = FoliageField3d::new(field);
        grass.view_distance = 3.5;
        grass.spacing = 0.01;
        grass.blade_width = 0.006;
        grass.blade_height_min = 0.055;
        grass.blade_height_max = 0.10;
        let field = world.spawn(grass).id();
        let camera = world.spawn(Camera3d::default()).id();
        let image = capture.image();
        let viewport = ViewportRect::from_extent(capture.extent).unwrap();
        let counts = [0.0, 42_000.0].map(|x| {
            let translation = Vec3::X * x;
            let eye = translation + Vec3::new(0.0, 1.9, 1.4);
            world
                .entity_mut(field)
                .insert(GlobalTransform3d::from_transform(
                    Transform3d::from_translation(translation),
                ));
            world
                .entity_mut(camera)
                .insert(GlobalTransform3d::from_transform(
                    Transform3d::from_translation(eye),
                ));
            let view = view(
                image,
                camera,
                viewport,
                eye,
                translation + Vec3::Y * 0.53,
                orthographic(1.2),
            );
            let (frames, _) = capture.draw(&world, &[image], &[view]);
            frames[0]
                .iter()
                .copied()
                .filter(|&pixel| green(pixel))
                .count()
        });
        assert!(
            counts[0] > 5_000 && counts[1] > 5_000,
            "near and far green coverage {counts:?}"
        );
        assert!(
            counts[0].abs_diff(counts[1]) < counts[0] / 5,
            "near and far green coverage {counts:?}"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn grass_slots_shrink_and_expire_after_sustained_underuse() {
        let mut capture = Capture::new(96, 64);
        let mut world = scene();
        let field = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(10.0), 1.0).unwrap());
        let mut grass = FoliageField3d::new(field);
        grass.max_blades = 4_096;
        let field = world.spawn(grass).id();
        let camera = world.spawn(Camera3d::default()).id();
        let image = capture.image();
        let view = view(
            image,
            camera,
            ViewportRect::from_extent(capture.extent).unwrap(),
            Vec3::new(0.0, 5.0, 8.0),
            Vec3::ZERO,
            orthographic(8.0),
        );
        let (initial, _) = capture.draw(&world, &[image], &[view]);
        assert!(initial[0].iter().copied().any(green));
        let mut buffers = |world: &World| {
            capture
                .draw(world, &[image], &[view])
                .1
                .work
                .created_buffer_calls
        };
        assert_eq!(buffers(&world), 0);
        world.get_mut::<FoliageField3d>(field).unwrap().max_blades = 32;
        for _ in 0..60 {
            assert_eq!(buffers(&world), 0);
        }
        assert_eq!(
            buffers(&world),
            1,
            "replace only the oversized blade buffer"
        );
        assert_eq!(buffers(&world), 0);
        world.get_mut::<FoliageField3d>(field).unwrap().enabled = false;
        for _ in 0..61 {
            assert_eq!(buffers(&world), 0);
        }
        world.get_mut::<FoliageField3d>(field).unwrap().enabled = true;
        assert!(buffers(&world) >= 3, "rebuild the expired slot on return");
        assert_eq!(buffers(&world), 0);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn procedural_oak_renders_distinct_bark_and_canopy() {
        let tree =
            ProceduralTree3d::generate(&TreeParams::from_preset(TreePreset::Oak, 42)).unwrap();
        let mut capture = Capture::new(384, 256);
        let mut world = scene();
        world.spawn((Mesh3d(Arc::clone(&tree.bark[0])), tree.bark_material));
        world.spawn((Mesh3d(Arc::clone(&tree.canopy[0])), tree.canopy_material));
        let camera = world
            .spawn(Camera3d {
                msaa: MsaaSamples::X4,
                ..Default::default()
            })
            .id();
        let image = capture.image();
        let viewport = ViewportRect::from_extent(capture.extent).unwrap();
        let view = view(
            image,
            camera,
            viewport,
            Vec3::new(10.0, 6.5, 13.0),
            Vec3::new(0.0, 4.7, 0.0),
            Projection3d::Perspective {
                fov_y: FRAC_PI_4,
                near: 0.1,
                far: Some(100.0),
            },
        );
        let (images, _) = capture.draw(&world, &[image], &[view]);
        save_capture("oak", capture.extent, &images[0]);
        let foliage = images[0]
            .iter()
            .copied()
            .filter(|&pixel| green(pixel))
            .count();
        let trunk = images[0]
            .iter()
            .copied()
            .filter(|&pixel| brown(pixel))
            .count();
        assert!(
            foliage > 3_000 && trunk > 300,
            "canopy pixels={foliage}, bark pixels={trunk}"
        );
    }

    fn save_capture(name: &str, extent: Extent2d, pixels: &[[u8; 4]]) {
        use std::io::Write;
        if let Some(dir) = std::env::var_os("NARA_9C_CAPTURE") {
            let path = std::path::PathBuf::from(dir).join(format!("{name}.ppm"));
            let mut writer = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
            writeln!(writer, "P6\n{} {}\n255", extent.width, extent.height).unwrap();
            for pixel in pixels {
                writer.write_all(&pixel[..3]).unwrap();
            }
        }
    }
}
