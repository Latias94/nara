use nara_asset::model::{AlphaMode, AuxVertexStream3d, MeshAuxVertex};
use nara_render_3d::material::MaterialParameters;
use nara_render_core::gpu::post_process::HdrSettings;

use super::*;

#[derive(MaterialParameters)]
struct Animation {
    #[material(id = "animation.shift")]
    shift: f32,
    #[material(id = "animation.red")]
    red: f32,
}

const ANIMATED: &str = r"
fn read_shift(output: ptr<function, f32>) {
    *output = material_parameters.shift;
}

fn displace() -> f32 {
    var shift = 0.0;
    read_shift(&shift);
    return shift;
}

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(vec3f(displace(), 0.0, 0.0), input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let alpha = select(0.0, 1.0, input.uv0.x <= material_parameters.red + 0.3);
    return SurfaceOverrideOutput(vec4f(input.base_color.rgb, alpha), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return vec3f(material_parameters.red, 0.18, 0.32);
}
";

#[test]
#[ignore = "requires native Vulkan"]
fn dynamic_material_parameters_reuse_gpu_slots_and_replay_submitted_vertex_displacement() {
    const WARMUP: u64 = 6;
    let mut fixture = Fixture::with_config(OffscreenRunnerConfig {
        warmup_frames: WARMUP,
        assert_zero_steady_allocations: true,
        ..Default::default()
    });
    fixture.observations.borrow_mut().capture_color = true;
    fixture.observations.borrow_mut().capture_normals = true;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    fixture
        .world()
        .entity_mut(camera)
        .insert(HdrSettings::linear());
    let mesh = geometry::quad(Vec2::splat(0.6)).unwrap();
    let material = ShaderMaterial3d::from_parameters_with_options(
        ANIMATED,
        &Animation {
            shift: 0.0,
            red: 0.25,
        },
        Material3dOptions {
            tier: MaterialLayoutTier::UnlitCustom,
            vertex_bounds_padding: 0.45,
            ..Default::default()
        },
    )
    .unwrap();
    let centers = [Vec3::new(-1.25, 0.0, -4.0), Vec3::new(1.25, 0.0, -4.0)];
    let auxiliary: AuxVertexStream3d = vec![MeshAuxVertex::default(); mesh.positions().len()];
    let auxiliary = Arc::new((*mesh).clone().with_aux(Some(auxiliary)).unwrap());
    let entities: [Entity; 2] = std::array::from_fn(|index| {
        let world = fixture.world();
        let entity = spawn_mesh(
            world,
            Arc::clone([&mesh, &auxiliary][index]),
            centers[index],
        );
        world.entity_mut(entity).insert((
            material.clone(),
            StandardMaterial::default().alpha_mode(AlphaMode::Mask { cutoff: 0.5 }),
        ));
        entity
    });
    let mut harness = fixture.start();
    for _ in 0..WARMUP {
        drop(harness.frame());
    }
    let view = harness.observe(camera).view;
    let mapping = view.mapping_3d().unwrap();
    let mut previous = 0.0;
    for index in 0..=16 {
        let (shift, red) = if index % 2 == 0 {
            (0.375, 0.85)
        } else {
            (-0.3125, 0.30)
        };
        if index == 16 {
            harness.change(|world| {
                world
                    .get_mut::<ShaderMaterial3d>(entities[0])
                    .unwrap()
                    .set_parameters(&Animation {
                        shift: -0.40,
                        red: 0.05,
                    })
                    .unwrap();
            });
            harness.observations.borrow_mut().reject_frame = true;
            assert!(matches!(
                harness.runner.step(STEP),
                Err(OffscreenRunnerError::Gpu(WgpuRenderError::InvalidTarget(
                    "motion test rejected frame"
                )))
            ));
            // Aborting a submission retires its transient attachments. Still check that
            // the material buffers and bind groups survive and replay the submitted pose.
            // The rejected frame bypassed OffscreenRunner's normal submission wait.
            nara_render_core::gpu::poll_gpu(
                harness.runner.renderer().context(),
                None,
                Duration::from_secs(10),
            )
            .unwrap();
            harness.runner.renderer_mut().poll_gpu().unwrap();
            harness.runner.warm_up_again(1);
        }
        harness.change(|world| {
            for (&entity, direction) in entities.iter().zip([1.0, -1.0]) {
                world
                    .get_mut::<ShaderMaterial3d>(entity)
                    .unwrap()
                    .set_parameters(&Animation {
                        shift: direction * shift,
                        red,
                    })
                    .unwrap();
            }
        });
        let output = harness.frame();
        assert_eq!(output.report.work.created_buffer_calls, 0, "frame {index}");
        assert_eq!(
            output.report.work.created_geometry_bind_group_calls, 0,
            "frame {index}"
        );
        let pixels = harness.readback();
        for (center, direction) in centers.into_iter().zip([1.0, -1.0]) {
            let current_uv = projected(mapping, center + Vec3::X * (direction * shift));
            let previous_uv = projected(mapping, center + Vec3::X * (direction * previous));
            let column = (current_uv.x * EXTENT.width as f32) as u32;
            let row = EXTENT.height / 2;
            let (velocity, depth) = pixels.at(column, row);
            assert!(depth > 0.0, "animated mesh missing at {column}, {row}");
            let expected = current_uv - previous_uv;
            assert!(expected.x.abs() > 0.05);
            assert_velocity(velocity, expected, view.viewport);
            super::assert_half(velocity.x, expected.x);
            super::assert_half(velocity.y, expected.y);
            assert_eq!(
                pixels.normal.as_ref().unwrap()[(row * EXTENT.width + column) as usize],
                [0.0, 0.0, 1.0, 1.0]
            );
            let color = pixels.color.as_ref().unwrap()[(row * EXTENT.width + column) as usize];
            assert!((color[0] - red).abs() < 0.01, "frame {index}: {color:?}");

            let edge = projected(mapping, center + Vec3::X * (direction * shift + 0.20));
            let edge_column = (edge.x * EXTENT.width as f32) as u32;
            let (edge_velocity, edge_depth) = pixels.at(edge_column, row);
            if red > 0.5 {
                assert!(edge_depth > 0.0, "current mask dropped a covered pixel");
                assert_velocity(edge_velocity, expected, view.viewport);
            } else {
                assert_eq!(edge_depth, 0.0, "current mask retained a cutout pixel");
            }
        }
        if index == 15 {
            pixels.capture("dynamic-material-motion", MsaaSamples::Off);
        }
        previous = shift;
    }
    harness.runner.renderer_mut().check_errors().unwrap();
}

#[test]
#[ignore = "requires native Vulkan"]
fn displaced_multimesh_replays_wind_lod_parameters_appearance_and_submitted_poses() {
    use nara_asset::{
        AssetProductRef, AssetServer, Assets,
        model::{
            CustomShaderBinding3d, CustomShaderParamValue3d, Material3dAsset, Material3dDescriptor,
        },
    };
    use nara_render_3d::{
        CameraCut3d, GpuDrivenConfig, GpuDrivenMode, MultiMeshLod3d, Shader3dAsset,
    };
    use nara_scene::WorldWind3d;

    const SOURCE: &str = r"
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let x = material_parameters.shift + input.instance_color.x + input.wind_direction_speed.z * 0.0625;
    return VertexDisplacement(vec3f(x, 0.0, 0.0), input.world_normal, input.world_tangent);
}
";
    let options = Material3dOptions {
        vertex_bounds_padding: 1.,
        ..Default::default()
    };
    let shader_asset = |source: &str| {
        Shader3dAsset::from_compiled(
            nara_pbr_shader::compile_material_3d(
                source,
                Some(&Animation::parameter_layout().unwrap()),
                options,
            )
            .unwrap(),
        )
    };
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    let world = fixture.world();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let wind = world
        .spawn(WorldWind3d {
            speed: 0.,
            ..Default::default()
        })
        .id();
    let shader = AssetProductRef::from_bytes([53; 32]).unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<Shader3dAsset>(shader)
        .unwrap();
    world
        .get_resource_or_init::<Assets<Shader3dAsset>>()
        .insert(handle, shader_asset(SOURCE));
    let lod_material = |shift| {
        Material3dAsset::new(Material3dDescriptor {
            custom_shader: Some(Box::new(CustomShaderBinding3d {
                shader,
                interface_digest: None,
                textures: Vec::new(),
                parameters: [
                    (
                        "animation.shift".into(),
                        CustomShaderParamValue3d::F32(shift),
                    ),
                    ("animation.red".into(), CustomShaderParamValue3d::F32(0.)),
                ]
                .into(),
            })),
            ..Default::default()
        })
        .unwrap()
    };
    let lod = nara_asset::allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<Assets<Material3dAsset>>()
        .insert(lod, lod_material(0.));
    let base = ShaderMaterial3d::from_parameters_with_options(
        SOURCE,
        &Animation { shift: 0., red: 0. },
        options,
    )
    .unwrap();
    let centers = [Vec3::new(-1., 0., -4.), Vec3::new(1., 0., -16.)];
    let mut instances = centers.map(|position| MultiMesh3dInstance {
        transform: Affine3A::from_translation(position),
        color: Vec4::W,
        ..Default::default()
    });
    let mesh = geometry::quad(Vec2::splat(0.5)).unwrap();
    let batch = MultiMesh3d::from_mesh(
        mesh.clone(),
        MultiMesh3dInstances::new(instances.to_vec()).unwrap(),
    )
    .with_displacement_margin(1.)
    .with_lods([MultiMeshLod3d {
        material: Some(lod.into()),
        mesh: mesh.into(),
        min_distance: 10.,
        max_screen_fraction: None,
    }]);
    let host = world.spawn((batch, base)).id();
    let mut harness = fixture.start();
    for _ in 0..6 {
        harness.frame();
    }
    let mut previous = centers;
    let mut shifts = [0., 0.];
    let mut speed = 0.;
    let mut frame = 0;
    let mut reload_requested = None;
    let mut fallback_frames = 0;
    while frame < 16 {
        if frame == 10 {
            harness.change(|world| {
                world.get_mut::<WorldWind3d>(wind).unwrap().speed = 7.;
                world
                    .get_mut::<ShaderMaterial3d>(host)
                    .unwrap()
                    .set_parameters(&Animation {
                        shift: -0.5,
                        red: 0.,
                    })
                    .unwrap();
            });
            harness.observations.borrow_mut().reject_frame = true;
            assert!(matches!(
                harness.runner.step(STEP),
                Err(OffscreenRunnerError::Gpu(WgpuRenderError::InvalidTarget(
                    "motion test rejected frame"
                )))
            ));
            nara_render_core::gpu::poll_gpu(
                harness.runner.renderer().context(),
                None,
                Duration::from_secs(10),
            )
            .unwrap();
            harness.runner.renderer_mut().poll_gpu().unwrap();
        }
        harness.change(|world| {
            match frame {
                2 | 3 | 10 => {
                    // Keep base, old LOD and replacement centers a full quad apart
                    // so coverage identifies which shader was actually admitted.
                    shifts = if frame == 10 {
                        [-0.375, 0.125]
                    } else if frame == 3 {
                        [-0.25, 0.25]
                    } else {
                        [0.125, -0.125]
                    };
                    world
                        .get_mut::<ShaderMaterial3d>(host)
                        .unwrap()
                        .set_parameters(&Animation {
                            shift: shifts[0],
                            red: 0.,
                        })
                        .unwrap();
                    world
                        .resource_mut::<Assets<Material3dAsset>>()
                        .insert(lod, lod_material(shifts[1]));
                }
                4 => {
                    instances[1].color.x = 0.125;
                    world
                        .get_mut::<MultiMesh3d>(host)
                        .unwrap()
                        .instances
                        .set_colors(1, &[instances[1].color])
                        .unwrap();
                }
                5 => {
                    instances[0].transform.translation.y = 0.25;
                    world
                        .get_mut::<MultiMesh3d>(host)
                        .unwrap()
                        .instances
                        .set_range(0, &instances[..1])
                        .unwrap();
                }
                12 if reload_requested.is_none() => {
                    reload_requested = Some(std::time::Instant::now());
                    let replacement = SOURCE.replace("let x = ", "let x = 0.5 + ");
                    world
                        .resource_mut::<Assets<Shader3dAsset>>()
                        .insert(handle, shader_asset(&replacement));
                }
                14 => {
                    world.entity_mut(camera).insert(CameraCut3d::default());
                }
                _ => {}
            }
            if !matches!(frame, 2..=5) {
                speed = if frame % 2 == 0 { 1. } else { 3. };
            }
            world.get_mut::<WorldWind3d>(wind).unwrap().speed = speed;
        });
        harness.frame();
        let metrics = harness
            .runner
            .renderer_mut()
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .multi_mesh_update_metrics();
        if matches!(frame, 0 | 1 | 4 | 8 | 9) {
            assert_eq!(metrics.motion_upload_bytes, 0, "frame {frame}");
        }
        if frame == 4 {
            assert_eq!(metrics.appearance_upload_bytes, 32);
            assert_eq!(metrics.draw_upload_bytes, 0);
        }
        let observed = harness.observe(camera);
        assert_eq!(observed.metadata.temporal.reset_geometry, frame == 14);
        let view = observed.view;
        let mapping = view.mapping_3d().unwrap();
        let pixels = harness.readback();
        // A live replacement compiles asynchronously. Detect promotion by coverage, never by velocity.
        let promoted = if frame == 12 {
            let new_center =
                centers[1] + Vec3::X * (shifts[1] + instances[1].color.x + speed * 0.0625 + 0.5);
            let point = view.world_to_viewport_3d(new_center).unwrap();
            assert!(
                reload_requested.unwrap().elapsed() < Duration::from_secs(20),
                "LOD replacement never became resident"
            );
            pixels.at(point.x as u32, point.y as u32).1 > 0.
        } else {
            frame > 12
        };
        let fallback = frame == 12 && !promoted;
        let admission_changed = frame == 12 && (promoted || fallback_frames == 0);
        if fallback {
            fallback_frames += 1;
        } else if frame == 12 {
            assert!(
                fallback_frames > 0,
                "native replacement skipped the pending frame"
            );
        }
        for i in 0..2 {
            let reload = if i == 1 && promoted { 0.5 } else { 0. };
            let shift = if fallback { shifts[0] } else { shifts[i] };
            let current = Vec3::from(instances[i].transform.translation)
                + Vec3::X * (shift + instances[i].color.x + speed * 0.0625 + reload);
            let point = view.world_to_viewport_3d(current).unwrap();
            let (velocity, depth) = pixels.at(point.x as u32, point.y as u32);
            assert!(depth > 0., "frame {frame}, draw {i} missing");
            let expected = if admission_changed || frame == 14 {
                Vec2::ZERO
            } else {
                projected(mapping, current) - projected(mapping, previous[i])
            };
            assert!(
                (velocity - expected).abs().max_element() < 0.001,
                "frame {frame}, slot {i}: {velocity:?} vs {expected:?}"
            );
            assert_velocity(velocity, expected, view.viewport);
            assert_half(velocity.x, expected.x);
            assert_half(velocity.y, expected.y);
            previous[i] = current;
        }
        if frame != 12 || promoted {
            frame += 1;
        }
    }
    harness.runner.renderer_mut().check_errors().unwrap();
}
