use std::{cell::RefCell, rc::Rc, sync::Arc};

use nara_animation::{
    CompiledSkinLayout, CrowdAgentAnimState, CrowdLodPolicy, CrowdLodTier, SkeletalClipAsset,
    SkinnedCrowdEvaluator, build_uncompressed_skeletal_clip,
};
use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, SkeletonAsset, SkeletonJoint,
    VertexSkin,
};
use nara_core::{Affine3A, Color, Mat4, Quat, Vec3, Vec4, camera::rh::view::look_at_mat4};
use nara_ecs::{Schedule, World};
use nara_render_3d::{
    Camera, CameraProjection, DirectionalLight, Gpu3dPass, GpuDrivenConfig, GpuDrivenMode, Mesh3d,
    MotionVectors3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d,
    Render3dShared, ShadowConfig3d, SkinnedMultiMesh3d, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewPipelineId, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, GraphPass, PostProcessPass, PostProcessStage, RenderInput, RenderPassContext,
        Renderer, WgpuRenderError, post_process::HdrSettings,
    },
    graph::PassId,
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use super::common::{read_image, wait_for_submission};

use crate::request_gpu;

/// Builds a 2-segment articulated character mesh (torso on joint 0, waving arm/head on joint 1
/// plus upper chain weights up to `joint_count - 1`) so GPU skinning visibly moves vertices.
fn build_skinned_character_mesh(joint_count: usize, detail_rings: usize) -> Arc<MeshAsset> {
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut uvs = Vec::new();
    let mut skins = Vec::new();
    let mut indices = Vec::new();

    let mut add_box = |center: Vec3, half: Vec3, joint: u16| {
        let base = positions.len() as u32;
        let faces: [([Vec3; 4], Vec3); 6] = [
            (
                [
                    Vec3::new(-1.0, -1.0, 1.0),
                    Vec3::new(1.0, -1.0, 1.0),
                    Vec3::new(1.0, 1.0, 1.0),
                    Vec3::new(-1.0, 1.0, 1.0),
                ],
                Vec3::Z,
            ),
            (
                [
                    Vec3::new(1.0, -1.0, -1.0),
                    Vec3::new(-1.0, -1.0, -1.0),
                    Vec3::new(-1.0, 1.0, -1.0),
                    Vec3::new(1.0, 1.0, -1.0),
                ],
                Vec3::NEG_Z,
            ),
            (
                [
                    Vec3::new(1.0, -1.0, 1.0),
                    Vec3::new(1.0, -1.0, -1.0),
                    Vec3::new(1.0, 1.0, -1.0),
                    Vec3::new(1.0, 1.0, 1.0),
                ],
                Vec3::X,
            ),
            (
                [
                    Vec3::new(-1.0, -1.0, -1.0),
                    Vec3::new(-1.0, -1.0, 1.0),
                    Vec3::new(-1.0, 1.0, 1.0),
                    Vec3::new(-1.0, 1.0, -1.0),
                ],
                Vec3::NEG_X,
            ),
            (
                [
                    Vec3::new(-1.0, 1.0, 1.0),
                    Vec3::new(1.0, 1.0, 1.0),
                    Vec3::new(1.0, 1.0, -1.0),
                    Vec3::new(-1.0, 1.0, -1.0),
                ],
                Vec3::Y,
            ),
            (
                [
                    Vec3::new(-1.0, -1.0, -1.0),
                    Vec3::new(1.0, -1.0, -1.0),
                    Vec3::new(1.0, -1.0, 1.0),
                    Vec3::new(-1.0, -1.0, 1.0),
                ],
                Vec3::NEG_Y,
            ),
        ];
        for (corners, n) in faces {
            let fbase = positions.len() as u32;
            for (k, c) in corners.iter().enumerate() {
                positions.push(center + *c * half);
                normals.push(n);
                uvs.push(nara_core::Vec2::new(
                    if k == 1 || k == 2 { 1.0 } else { 0.0 },
                    if k >= 2 { 1.0 } else { 0.0 },
                ));
                skins.push(VertexSkin {
                    joints: [joint, 0, 0, 0],
                    weights: [1.0, 0.0, 0.0, 0.0],
                });
            }
            indices.extend_from_slice(&[fbase, fbase + 1, fbase + 2, fbase, fbase + 2, fbase + 3]);
        }
        let _ = base;
    };

    // Lower torso bound to joint 0.
    add_box(Vec3::new(0.0, 0.45, 0.0), Vec3::new(0.22, 0.45, 0.16), 0);
    // Upper torso / head bound to joint 1.
    add_box(
        Vec3::new(0.0, 1.18, 0.0),
        Vec3::new(0.18, 0.24, 0.16),
        1u16.min((joint_count - 1) as u16),
    );
    // Waving right arm bound to joint 2 (or highest joint on detail rings).
    for r in 0..detail_rings {
        let j = ((2 + r).min(joint_count - 1)) as u16;
        add_box(
            Vec3::new(0.32 + r as f32 * 0.08, 1.05 + r as f32 * 0.12, 0.0),
            Vec3::new(0.14, 0.10, 0.10),
            j,
        );
    }

    Arc::new(
        MeshAsset::new(
            positions,
            indices,
            MeshAttributes {
                normals: Some(normals),
                tex_coords_0: Some(uvs),
                skin: Some(skins),
                ..Default::default()
            },
        )
        .expect("valid skinned mesh"),
    )
}

fn build_chain_layout(joint_count: usize) -> Arc<CompiledSkinLayout> {
    let mut joints = Vec::with_capacity(joint_count);
    for i in 0..joint_count {
        let local = if i == 0 {
            Affine3A::IDENTITY
        } else {
            Affine3A::from_translation(Vec3::Y * 0.15)
        };
        let world_bind = Affine3A::from_translation(Vec3::Y * (i as f32 * 0.15));
        joints.push(SkeletonJoint {
            name: format!("j_{i}"),
            parent: i.checked_sub(1).map(|p| p as u32),
            local_transform: local,
            inverse_bind: world_bind.inverse(),
        });
    }
    let skeleton = SkeletonAsset::new(joints).unwrap();
    Arc::new(CompiledSkinLayout::try_from_skeleton(&skeleton).unwrap())
}

fn build_wave_pclip(joint_count: usize) -> Arc<SkeletalClipAsset> {
    let frame_count = 8usize;
    let mut frames = Vec::with_capacity(frame_count);
    for f in 0..frame_count {
        let phase = (f as f32 / frame_count as f32) * std::f32::consts::TAU;
        let mut frame = Vec::with_capacity(joint_count);
        for j in 0..joint_count {
            let t = if j == 0 {
                Vec3::new(0.0, 0.08 * phase.sin().abs(), 0.0)
            } else {
                Vec3::Y * 0.15
            };
            let r = match j {
                0 => Quat::from_rotation_y(0.25 * phase.sin()),
                1 => Quat::from_rotation_z(0.35 * phase.sin()),
                2 => Quat::from_rotation_z(0.85 * phase.cos()),
                _ => Quat::from_rotation_x(0.10 * phase.sin()),
            };
            frame.push(Transform {
                translation: t,
                rotation: r,
                scale: Vec3::ONE,
            });
        }
        frames.push(frame);
    }
    Arc::new(build_uncompressed_skeletal_clip(&frames, 8, true).unwrap())
}

fn look_at_transform(eye: Vec3, target: Vec3) -> Mat4 {
    look_at_mat4(eye, target, Vec3::Y).inverse()
}

fn make_frame(
    image: RenderImagePacket,
    view: ExtractedView,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    projection: CameraProjection,
    camera_world: Mat4,
) -> RenderFramePacket {
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        mapping: projection
            .view_mapping(camera_world, view.viewport)
            .unwrap()
            .into(),
        ..view
    });
    build_image_render_frame_packet(generation, frame, &views, image)
        .unwrap()
        .unwrap()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn skinned_crowd_10000_agents_indirect_draws_and_visual_png() {
    let gpu = request_gpu();
    let backend = gpu.adapter().get_info().backend;
    eprintln!(
        "skinned_crowd_10000 adapter: {:?}",
        gpu.adapter().get_info()
    );

    let joint_count = 20usize;
    let layout = build_chain_layout(joint_count);
    let clip = build_wave_pclip(joint_count);
    let mut evaluator = SkinnedCrowdEvaluator::new(
        layout,
        CrowdLodPolicy {
            lod1_distance: 32.0,
            lod2_distance: 55.0,
            lod1_active_bones: 16,
            lod1_stagger_divisor: 2,
            lod2_quantized_fps: 12.0,
            ..Default::default()
        },
    )
    .unwrap();
    let clip_idx = evaluator.register_clip(clip).unwrap();

    let rows = 100usize;
    let cols = 100usize;
    let total_agents = rows * cols; // 10,000 animated crowd agents!
    let mut instances_vec = Vec::with_capacity(total_agents);
    let mut agents = Vec::with_capacity(total_agents);
    for r in 0..rows {
        for c in 0..cols {
            let x = (c as f32 - (cols as f32 - 1.0) * 0.5) * 1.35;
            let z = -(r as f32) * 1.45 - 5.0;
            let pos = Vec3::new(x, 0.0, z);
            // Color gradient by depth so near LOD0, mid LOD1, and far LOD2 bands read clearly.
            let t_row = r as f32 / rows as f32;
            let t_col = c as f32 / cols as f32;
            let color = Vec4::new(
                0.22 + 0.72 * (1.0 - t_row),
                0.35 + 0.45 * t_col,
                0.28 + 0.65 * t_row,
                1.0,
            );
            instances_vec.push(MultiMesh3dInstance {
                transform: Affine3A::from_translation(pos),
                color,
                ..Default::default()
            });
            agents.push(CrowdAgentAnimState {
                clip_index: clip_idx,
                time_seconds: ((r * 7 + c * 3) % 32) as f64 * 0.03125,
                world_position: pos,
                min_tier: None,
                agent_id: Some((r * cols + c) as u64),
            });
        }
    }

    let eye = Vec3::new(0.0, 14.0, 14.0);
    let target = Vec3::new(0.0, 1.5, -36.0);
    let cam_world = look_at_transform(eye, target);
    let proj = CameraProjection::Perspective {
        fov_y: 0.92,
        near: 0.25,
        far: Some(260.0),
    };

    let eval_out = evaluator.evaluate(&agents, &[eye]).unwrap();
    assert_eq!(eval_out.joints_per_instance, joint_count as u32);
    assert!(eval_out.tier_counts[CrowdLodTier::Full as usize] > 0);
    assert!(eval_out.tier_counts[CrowdLodTier::FastLane as usize] > 0);
    assert!(eval_out.tier_counts[CrowdLodTier::SharedCache as usize] > 5000);
    assert!(
        eval_out.shared_palette_count <= 32,
        "10k far crowd should share a compact quantized palette table, got {}",
        eval_out.shared_palette_count
    );

    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 1024,
        shadow_distance: 140.0,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            intensity: 3.5,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_y(0.55) * Quat::from_rotation_x(-0.72),
            ..Default::default()
        },
    ));

    // Plaza ground plane (standard opaque cuboid, indirect-eligible).
    let ground_mat = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgb(0.68, 0.72, 0.66),
        roughness: 0.9,
        ..Default::default()
    })
    .unwrap();
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(220.0, 0.4, 220.0)).unwrap()),
        StandardMaterial::from_asset(Arc::new(ground_mat)),
        Transform::from_translation(Vec3::new(0.0, -0.2, -75.0)),
    ));

    let lod0_mesh = build_skinned_character_mesh(joint_count, 2);
    let lod1_mesh = build_skinned_character_mesh(joint_count, 1);
    let crowd_mat = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::WHITE,
        roughness: 0.55,
        ..Default::default()
    })
    .unwrap();
    let mut skinned_comp = SkinnedMultiMesh3d::new(joint_count as u32).unwrap();
    skinned_comp
        .palettes
        .set_shared_palettes(
            eval_out.joints_per_instance,
            eval_out.matrices,
            eval_out.instance_palette_slots,
            Vec::new(),
        )
        .unwrap();

    let crowd_entity = world
        .spawn((
            MultiMesh3d::from_mesh(lod0_mesh, MultiMesh3dInstances::new(instances_vec).unwrap())
                .with_lods([MultiMeshLod3d {
                    material: None,
                    mesh: lod1_mesh.into(),
                    min_distance: 32.0,
                    max_screen_fraction: None,
                }]),
            StandardMaterial::from_asset(Arc::new(crowd_mat)),
            skinned_comp,
            Transform::IDENTITY,
        ))
        .id();

    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);

    let extent = Extent2d::new(640, 360).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let cam_entity = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam_entity,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(cam_world, viewport).unwrap(),
        0,
        Some(Color::rgb(0.45, 0.65, 0.90)),
    );

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();

    let mut final_pixels = Vec::new();
    for frame in 1u64..=4 {
        let t0 = std::time::Instant::now();
        if frame > 1 {
            for agent in &mut agents {
                agent.time_seconds += 0.08;
            }
            let next_eval = evaluator.evaluate(&agents, &[eye]).unwrap();
            let t_eval = t0.elapsed();
            let total_palettes = next_eval.total_palette_count();
            world
                .get_mut::<SkinnedMultiMesh3d>(crowd_entity)
                .unwrap()
                .palettes
                .set_shared_palettes(
                    next_eval.joints_per_instance,
                    next_eval.matrices,
                    next_eval.instance_palette_slots,
                    Vec::new(),
                )
                .unwrap();
            eprintln!(
                "[{backend:?}] crowd 10k frame {frame} eval={t_eval:?} set_palettes={:?} total_palettes={total_palettes}",
                t0.elapsed() - t_eval,
            );
        }
        let t_sp = std::time::Instant::now();
        spatial.run(&mut world);
        let t_ren = std::time::Instant::now();
        let packet = make_frame(image, view, generation, frame, proj, cam_world);
        let input = RenderInput::capture(&world, packet);
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        eprintln!(
            "[{backend:?}] crowd 10k frame {frame} spatial={:?} render={:?}",
            t_ren - t_sp,
            t_ren.elapsed()
        );
        let stats = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap()
            .gpu_driven_stats(view.target, view.id)
            .expect("gpu_driven stats published");
        eprintln!(
            "[{backend:?}] crowd 10k frame {frame}: mode={:?} eligible_indirect={} cpu_fallback={} bufs={} texs={}",
            stats.active_mode,
            stats.eligible_indirect_draws,
            stats.cpu_fallback_draws,
            report.work.created_buffer_calls,
            report.work.created_texture_calls
        );
        assert_eq!(stats.active_mode, GpuDrivenMode::Indirect);
        assert_eq!(
            stats.cpu_fallback_draws, 0,
            "10k skinned crowd must render 100% GPU-driven indirect with 0 CPU fallbacks"
        );
        // Single crowd host (2 LODs) + ground plane = <= 4 indirect main-color draws!
        assert!(
            stats.eligible_indirect_draws <= 4,
            "expected <= 4 indirect draws for crowd+ground, got {}",
            stats.eligible_indirect_draws
        );
        if frame >= 3 {
            assert_eq!(
                (
                    report.work.created_buffer_calls,
                    report.work.created_texture_calls
                ),
                (0, 0),
                "steady-state animated 10k crowd must perform 0 GPU allocations"
            );
        }
        if frame == 4 {
            final_pixels = read_image(&gpu, &output);
        } else {
            // Let each submitted frame retire its pooled textures, ring buffers, and
            // CSM history page before asserting steady-state zero allocations.
            drop(output);
            wait_for_submission(&gpu, report.submission);
        }
    }

    // Verify rendered crowd has colorful shaded foreground & shadows on the plaza.
    let sky = [115u8, 166, 230];
    let non_sky = final_pixels
        .iter()
        .filter(|p| {
            p[0].abs_diff(sky[0]) > 25 || p[1].abs_diff(sky[1]) > 25 || p[2].abs_diff(sky[2]) > 25
        })
        .count();
    assert!(
        non_sky > (extent.width * extent.height / 4) as usize,
        "expected extensive shaded 10k crowd pixels, found only {non_sky}"
    );

    if let Some(path) = std::env::var_os("NARA_W106_D_CROWD_PNG") {
        let path = std::path::PathBuf::from(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        write_rgba8_png(
            &path,
            extent.width,
            extent.height,
            bytemuck::cast_slice(&final_pixels),
        )
        .unwrap();
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn skinned_multi_pose_only_bounds_expansion_keeps_arm_visible_when_root_outside_frustum() {
    let gpu = request_gpu();
    let mesh = build_skinned_character_mesh(4, 1);

    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.spawn((
        DirectionalLight {
            shadows_enabled: false,
            intensity: 3.5,
            ..Default::default()
        },
        Transform::from_rotation(Quat::from_rotation_x(-0.4)),
    ));

    // Root placed strictly OUTSIDE camera ortho frustum (camera views X in [-1.5, +1.5],
    // root is at X = -3.6 with local bounds within ~[-0.3, +0.5]).
    let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(-3.6, -0.5, -5.0)),
        color: Vec4::new(1.0, 0.25, 0.15, 1.0),
        ..Default::default()
    }])
    .unwrap();
    let mat = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgb(0.95, 0.1, 0.05),
        emissive: Color::rgb(0.8, 0.05, 0.02).into(),
        ..Default::default()
    })
    .unwrap();

    let mut skinned = SkinnedMultiMesh3d::new(4).unwrap();
    skinned
        .palettes
        .set_unique_palettes(4, vec![Mat4::IDENTITY; 4], Vec::new())
        .unwrap();
    let host = world
        .spawn((
            MultiMesh3d::from_mesh(mesh, instances),
            StandardMaterial::from_asset(Arc::new(mat)),
            skinned,
            Transform::IDENTITY,
        ))
        .id();

    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);

    let extent = Extent2d::new(128, 128).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let proj = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 3.0,
        near: 0.1,
        far: 20.0,
    };
    let cam = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    );

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();

    // Frame 1: bind pose outside frustum -> 0 red pixels.
    spatial.run(&mut world);
    let (out1, _) = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(
                &world,
                make_frame(image, view, generation, 1, proj, Mat4::IDENTITY),
            ),
        )
        .unwrap();
    let px1 = read_image(&gpu, &out1);
    let red1 = px1.iter().filter(|p| p[0] > 120 && p[2] < 80).count();
    assert_eq!(red1, 0, "bind-pose agent outside frustum must be culled");

    // Frame 2: POSE-ONLY update (zero MultiMesh3dInstances / Transform changes!) reaches joint 2
    // arm +3.5m into +X right across the viewport center!
    let mut reached = vec![Mat4::IDENTITY; 4];
    reached[2] = Mat4::from_translation(Vec3::new(3.5, -0.5, 0.0));
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_unique_palettes(4, reached, Vec::new())
        .unwrap();

    spatial.run(&mut world);
    let (out2, _) = renderer
        .render_to_image(
            &world,
            &RenderInput::capture(
                &world,
                make_frame(image, view, generation, 2, proj, Mat4::IDENTITY),
            ),
        )
        .unwrap();
    let px2 = read_image(&gpu, &out2);
    let non_black2 = px2
        .iter()
        .filter(|p| p[0] > 10 || p[1] > 10 || p[2] > 10)
        .count();
    let max_rgb2 = px2.iter().fold([0u8; 3], |acc, p| {
        [acc[0].max(p[0]), acc[1].max(p[1]), acc[2].max(p[2])]
    });
    eprintln!("pose_only frame2 non_black={non_black2} max_rgb={max_rgb2:?}");
    let red2 = px2.iter().filter(|p| p[0] > 120 && p[2] < 80).count();
    assert!(
        red2 > 20,
        "pose-only palette update MUST expand conservative bounds and draw the arm inside frustum (got {red2} red pixels)"
    );
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn skinned_multi_motion_history_shared_split_reshared_replacement_and_discard() {
    struct VelocityProbe {
        buffer: wgpu::Buffer,
        row: u32,
        reject_next: Rc<RefCell<bool>>,
    }
    impl PostProcessPass for VelocityProbe {
        fn required_view_transients(&self) -> &[&'static str] {
            &[Render3dShared::VELOCITY_LABEL]
        }
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            graph: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let velocity = graph.read(1)?.texture.unwrap();
            if *self.reject_next.borrow() {
                *self.reject_next.borrow_mut() = false;
                return Err(WgpuRenderError::InvalidTarget("synthetic discard"));
            }
            context.encoder.copy_texture_to_buffer(
                velocity.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        bytes_per_row: Some(self.row),
                        ..Default::default()
                    },
                },
                velocity.size(),
            );
            Ok(())
        }
    }

    fn decode_f16(bits: u16) -> f32 {
        let sign = ((bits >> 15) & 1) as u32;
        let exp = ((bits >> 10) & 0x1f) as i32;
        let frac = (bits & 0x3ff) as u32;
        let f32_bits = if exp == 0 {
            if frac == 0 {
                sign << 31
            } else {
                let mut f = frac;
                let mut e = -14i32;
                while (f & 0x400) == 0 {
                    f <<= 1;
                    e -= 1;
                }
                (sign << 31) | (((e + 127) as u32) << 23) | ((f & 0x3ff) << 13)
            }
        } else if exp == 31 {
            (sign << 31) | (0xff << 23) | (frac << 13)
        } else {
            (sign << 31) | (((exp - 15 + 127) as u32) << 23) | (frac << 13)
        };
        f32::from_bits(f32_bits)
    }

    let gpu = request_gpu();
    let extent = Extent2d::new(128, 64).unwrap();
    // Velocity is `TEMPORAL_VELOCITY_FORMAT` (`Rgba16Float`, 8 bytes/pixel).
    let row = (extent.width * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let read_buf = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("w106d_vel_read"),
        size: u64::from(row) * u64::from(extent.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let reject_next = Rc::new(RefCell::new(false));

    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let mesh = build_skinned_character_mesh(2, 0);
    let instances = MultiMesh3dInstances::new(vec![
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(-1.2, -0.5, -5.0)),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(1.2, -0.5, -5.0)),
            ..Default::default()
        },
    ])
    .unwrap();
    let mut skinned = SkinnedMultiMesh3d::new(2).unwrap();
    // Frame 1: shared palette [0, 0].
    skinned
        .palettes
        .set_shared_palettes(2, vec![Mat4::IDENTITY; 2], vec![0, 0], Vec::new())
        .unwrap();
    let host = world
        .spawn((MultiMesh3d::from_mesh(mesh, instances), skinned))
        .id();

    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);

    let proj = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 3.0,
        near: 0.1,
        far: 20.0,
    };
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let cam = world
        .spawn((
            Camera::pbr_3d(),
            HdrSettings::linear(),
            MotionVectors3d::default(),
        ))
        .id();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    );

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    renderer
        .passes_mut()
        .register_post_process(
            PassId("w106d.velocity_probe"),
            PostProcessStage::BeforeToneMapping,
            VelocityProbe {
                buffer: read_buf.clone(),
                row,
                reject_next: reject_next.clone(),
            },
        )
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();

    let read_velocity_half = |gpu: &GpuContext, buf: &wgpu::Buffer| -> Vec<[f32; 2]> {
        let (tx, rx) = std::sync::mpsc::channel();
        buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            tx.send(r).unwrap();
        });
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .unwrap();
        rx.recv().unwrap().unwrap();
        let data = buf.slice(..).get_mapped_range().unwrap();
        let mut out = Vec::with_capacity((extent.width * extent.height) as usize);
        for line in data.chunks_exact(row as usize) {
            for px in line[..extent.width as usize * 8].as_chunks::<8>().0 {
                let vx = decode_f16(u16::from_le_bytes([px[0], px[1]]));
                let vy = decode_f16(u16::from_le_bytes([px[2], px[3]]));
                out.push([vx, vy]);
            }
        }
        drop(data);
        buf.unmap();
        out
    };

    let sample_side_avg_vx = |vel: &[[f32; 2]], right_half: bool| -> f32 {
        let mut sum = 0.0f32;
        let mut count = 0usize;
        for y in 0..extent.height as usize {
            let xs = if right_half {
                extent.width as usize / 2..extent.width as usize
            } else {
                0..extent.width as usize / 2
            };
            for x in xs {
                let v = vel[y * extent.width as usize + x][0];
                if v.abs() > 1e-4 {
                    sum += v;
                    count += 1;
                }
            }
        }
        assert!(
            count > 10,
            "expected non-zero motion pixels on side right={right_half}"
        );
        sum / count as f32
    };

    let mut frame = 0u64;
    let mut step = |world: &mut World| -> Result<Vec<[f32; 2]>, WgpuRenderError> {
        spatial.run(world);
        frame += 1;
        let packet = make_frame(image, view, generation, frame, proj, Mat4::IDENTITY);
        let input = RenderInput::capture(world, packet);
        let (_, _) = renderer.render_to_image(world, &input)?;
        let sub = gpu.queue().submit([]);
        wait_for_submission(&gpu, sub);
        Ok(read_velocity_half(&gpu, &read_buf))
    };

    // Frame 1: shared [0, 0] baseline.
    let _ = step(&mut world).unwrap();

    // Frame 2: shared -> split [0, 1]. Instance 0 moves +0.4 X, instance 1 moves -0.4 X via bones!
    let p_right = Mat4::from_translation(Vec3::new(0.4, 0.0, 0.0));
    let p_left = Mat4::from_translation(Vec3::new(-0.4, 0.0, 0.0));
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_shared_palettes(
            2,
            vec![p_right, p_right, p_left, p_left],
            vec![0, 1],
            Vec::new(),
        )
        .unwrap();
    let v2 = step(&mut world).unwrap();
    let left_vx = sample_side_avg_vx(&v2, false);
    let right_vx = sample_side_avg_vx(&v2, true);
    assert!(
        left_vx.signum() != right_vx.signum(),
        "split palettes must yield opposite motion vectors for left ({left_vx}) vs right ({right_vx})"
    );

    // Frame 3: offset reshuffle [1, 0] + re-share [0, 0] on Frame 4.
    let p_right2 = Mat4::from_translation(Vec3::new(0.7, 0.0, 0.0));
    let p_left2 = Mat4::from_translation(Vec3::new(-0.7, 0.0, 0.0));
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_shared_palettes(
            2,
            vec![p_left2, p_left2, p_right2, p_right2],
            vec![1, 0],
            Vec::new(),
        )
        .unwrap();
    let v3 = step(&mut world).unwrap();
    assert!(
        sample_side_avg_vx(&v3, false).signum() == left_vx.signum()
            && sample_side_avg_vx(&v3, true).signum() == right_vx.signum(),
        "palette offset reshuffle must preserve accurate per-instance motion direction"
    );

    // Frame 4: re-share both back to identity [0, 0] -> opposite direction to Frame 3!
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_shared_palettes(2, vec![Mat4::IDENTITY; 2], vec![0, 0], Vec::new())
        .unwrap();
    let v4 = step(&mut world).unwrap();
    assert!(
        sample_side_avg_vx(&v4, false).signum() != left_vx.signum()
            && sample_side_avg_vx(&v4, true).signum() != right_vx.signum(),
        "re-sharing back to bind pose must invert motion direction cleanly"
    );

    // Frame 5: same-length instance replacement [A, B] -> [B, A] with `reset_motion_history()`
    // must NOT emit huge cross-instance velocity!
    {
        let mut multi = world.get_mut::<MultiMesh3d>(host).unwrap();
        multi.instances = MultiMesh3dInstances::new(vec![
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(1.2, -0.5, -5.0)),
                ..Default::default()
            },
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(-1.2, -0.5, -5.0)),
                ..Default::default()
            },
        ])
        .unwrap();
        multi.reset_motion_history();
    }
    let v5 = step(&mut world).unwrap();
    let max_v5 = v5
        .iter()
        .map(|v| v[0].abs().max(v[1].abs()))
        .fold(0.0f32, f32::max);
    assert!(
        max_v5 < 1e-3,
        "reset_motion_history() after same-length swap must zero stale velocity (max={max_v5})"
    );

    // Frame 6 (discarded submission!) moves bones +0.6, then Frame 7 submits at +0.6 ->
    // Frame 7 MUST still report velocity relative to Frame 5 (0.0 -> +0.6), NOT 0 velocity!
    let p_jump = Mat4::from_translation(Vec3::new(0.6, 0.0, 0.0));
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_shared_palettes(2, vec![p_jump, p_jump], vec![0, 0], Vec::new())
        .unwrap();
    *reject_next.borrow_mut() = true;
    let discarded = step(&mut world);
    assert!(discarded.is_err(), "synthetic discard frame should fail");

    let v7 = step(&mut world).unwrap();
    let avg_left_7 = sample_side_avg_vx(&v7, false);
    assert!(
        avg_left_7.abs() > 0.02,
        "after a discarded submission, next frame must still compare against last submitted pose (got {avg_left_7})"
    );
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn skinned_multi_capacity_guard_returns_typed_skin_palette_error() {
    let gpu = request_gpu();
    let max_binding_bytes = gpu.device().limits().max_storage_buffer_binding_size;
    // Skip only on adapters advertising an extraordinarily huge single-binding limit (> 512 MiB)
    // to keep test memory bounded; on WebGPU Core / 128-256 MiB limits we directly exceed the cap.
    if max_binding_bytes > 512 * 1024 * 1024 {
        eprintln!(
            "skipping live over-limit allocation: adapter max_storage_buffer_binding_size = {} MiB",
            max_binding_bytes / (1024 * 1024)
        );
        return;
    }
    let matrix_bytes = std::mem::size_of::<Mat4>() as u64;
    let joints = 64u32;
    let palettes_needed = ((max_binding_bytes / matrix_bytes) / u64::from(joints) + 1) as usize;
    let total_matrices = palettes_needed * joints as usize;

    let mesh = build_skinned_character_mesh(joints as usize, 0);
    let mut skinned = SkinnedMultiMesh3d::new(joints).unwrap();
    skinned
        .palettes
        .set_shared_palettes(
            joints,
            vec![Mat4::IDENTITY; total_matrices],
            vec![0],
            Vec::new(),
        )
        .unwrap();

    let mut world = World::new();
    world.spawn((
        MultiMesh3d::from_mesh(
            mesh,
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
        ),
        skinned,
    ));
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);

    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let proj = CameraProjection::Perspective {
        fov_y: 0.9,
        near: 0.1,
        far: Some(40.0),
    };
    let cam = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    );

    let mut renderer = Renderer::new(gpu);
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let packet = make_frame(image, view, generation, 1, proj, Mat4::IDENTITY);
    let result = renderer.render_to_image(&world, &RenderInput::capture(&world, packet));
    assert!(
        matches!(result, Err(WgpuRenderError::Capacity("3D skin palette"))),
        "exceeding max_storage_buffer_binding_size must return Capacity(\"3D skin palette\"), got {:?}",
        result.err()
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn skinned_multi_visible_prefix_n_to_k_to_n_preserves_pose_bounds_winding_and_motion() {
    struct VelocityProbe {
        buffer: wgpu::Buffer,
        row: u32,
    }
    impl PostProcessPass for VelocityProbe {
        fn required_view_transients(&self) -> &[&'static str] {
            &[Render3dShared::VELOCITY_LABEL]
        }
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            graph: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let velocity = graph.read(1)?.texture.unwrap();
            context.encoder.copy_texture_to_buffer(
                velocity.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        bytes_per_row: Some(self.row),
                        ..Default::default()
                    },
                },
                velocity.size(),
            );
            Ok(())
        }
    }

    fn decode_f16(bits: u16) -> f32 {
        let sign = ((bits >> 15) & 1) as u32;
        let exp = ((bits >> 10) & 0x1f) as i32;
        let frac = (bits & 0x3ff) as u32;
        let f32_bits = if exp == 0 {
            if frac == 0 {
                sign << 31
            } else {
                let mut f = frac;
                let mut e = -14i32;
                while (f & 0x400) == 0 {
                    f <<= 1;
                    e -= 1;
                }
                (sign << 31) | (((e + 127) as u32) << 23) | ((f & 0x3ff) << 13)
            }
        } else if exp == 31 {
            (sign << 31) | (0xff << 23) | (frac << 13)
        } else {
            (sign << 31) | (((exp - 15 + 127) as u32) << 23) | (frac << 13)
        };
        f32::from_bits(f32_bits)
    }

    let gpu = request_gpu();
    let extent = Extent2d::new(128, 128).unwrap();
    // Velocity is `TEMPORAL_VELOCITY_FORMAT` (`Rgba16Float`, 8 bytes/pixel).
    let row = (extent.width * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let vel_buf = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("w106_af3_prefix_vel"),
        size: u64::from(row) * u64::from(extent.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    let mesh = build_skinned_character_mesh(4, 1);
    let mat = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgb(0.95, 0.15, 0.10),
        emissive: Color::rgb(0.85, 0.10, 0.05).into(),
        ..Default::default()
    })
    .unwrap();

    // 4 instances (N=4): instance 0 root is OUTSIDE camera X=[-1.5, 1.5] at X=-3.6 (only visible
    // when joint 2 reaches +3.5 X, proving BOTH pose AND expanded bounds stay active!).
    // Instance 1 sits inside viewport with a reflected joint palette (proving winding stays active!).
    // Instances 2..4 sit at +X outside the prefix K=2.
    let instances = MultiMesh3dInstances::new(vec![
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(-3.6, -0.5, -5.0)),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(0.8, -0.5, -5.0)),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(6.0, -0.5, -5.0)),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(8.0, -0.5, -5.0)),
            ..Default::default()
        },
    ])
    .unwrap();

    let make_palettes = |arm_x: f32, inst1_x: f32| {
        let mut p0 = vec![Mat4::IDENTITY; 4];
        p0[2] = Mat4::from_translation(Vec3::new(arm_x, -0.5, 0.0));
        let refl = Mat4::from_translation(Vec3::new(inst1_x, 0.0, 0.0))
            * Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
        let p1 = vec![refl; 4];
        let mut all = Vec::with_capacity(8);
        all.extend_from_slice(&p0);
        all.extend_from_slice(&p1);
        all
    };

    let mut skinned = SkinnedMultiMesh3d::new(4).unwrap();
    // Full N=4 slot table kept throughout N -> K=2 -> N!
    // Inst 0 root at X=-3.6 (arm local +0.32 => bind X=-3.28); +2.65 reaches X=-0.63 (left half).
    skinned
        .palettes
        .set_shared_palettes(4, make_palettes(2.65, 0.0), vec![0, 1, 0, 1], Vec::new())
        .unwrap();

    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let host = world
        .spawn((
            MultiMesh3d::from_mesh(mesh, instances),
            StandardMaterial::from_asset(Arc::new(mat)),
            skinned,
            Transform::IDENTITY,
        ))
        .id();

    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);

    let proj = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 3.0,
        near: 0.1,
        far: 20.0,
    };
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let cam = world
        .spawn((
            Camera::pbr_3d(),
            HdrSettings::linear(),
            MotionVectors3d::default(),
        ))
        .id();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    );

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    renderer
        .passes_mut()
        .register_post_process(
            PassId("w106_af3.prefix_vel"),
            PostProcessStage::BeforeToneMapping,
            VelocityProbe {
                buffer: vel_buf.clone(),
                row,
            },
        )
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();

    let read_velocity = |gpu: &GpuContext, buf: &wgpu::Buffer| -> Vec<[f32; 2]> {
        let (tx, rx) = std::sync::mpsc::channel();
        buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            tx.send(r).unwrap();
        });
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(10)),
            })
            .unwrap();
        rx.recv().unwrap().unwrap();
        let data = buf.slice(..).get_mapped_range().unwrap();
        let mut out = Vec::with_capacity((extent.width * extent.height) as usize);
        for line in data.chunks_exact(row as usize) {
            for px in line[..extent.width as usize * 8].as_chunks::<8>().0 {
                out.push([
                    decode_f16(u16::from_le_bytes([px[0], px[1]])),
                    decode_f16(u16::from_le_bytes([px[2], px[3]])),
                ]);
            }
        }
        drop(data);
        buf.unmap();
        out
    };

    let mut frame = 0u64;
    let mut step = |world: &mut World| {
        spatial.run(world);
        frame += 1;
        let packet = make_frame(image, view, generation, frame, proj, Mat4::IDENTITY);
        let input = RenderInput::capture(world, packet);
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        let sub = gpu.queue().submit([]);
        wait_for_submission(&gpu, sub);
        let vel = read_velocity(&gpu, &vel_buf);
        (pixels, vel)
    };

    let count_red_half = |px: &[[u8; 4]], right_half: bool| -> usize {
        let w = extent.width as usize;
        let h = extent.height as usize;
        let xs = if right_half { w / 2..w } else { 0..w / 2 };
        (0..h)
            .flat_map(|y| xs.clone().map(move |x| px[y * w + x]))
            .filter(|p| p[0] > 120 && p[2] < 80)
            .count()
    };

    // Frame 1 (N=4): both inst 0's extended arm (left half) and reflected inst 1 (right half) render.
    let (px1, _) = step(&mut world);
    assert!(count_red_half(&px1, false) > 20, "N=4 inst 0 arm visible");
    assert!(
        count_red_half(&px1, true) > 20,
        "N=4 reflected inst 1 visible"
    );

    // Frame 2 (K=2 visible prefix with full N=4 palette table!): keep moving bones.
    world.get_mut::<MultiMesh3d>(host).unwrap().visible_count = Some(2);
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_shared_palettes(4, make_palettes(2.80, -0.15), vec![0, 1, 0, 1], Vec::new())
        .unwrap();
    let (px2, _) = step(&mut world);
    assert!(
        count_red_half(&px2, false) > 20,
        "K=2 visible prefix MUST keep inst 0 skinning + bounds active (not bind pose!)"
    );
    assert!(
        count_red_half(&px2, true) > 20,
        "K=2 visible prefix MUST keep reflected inst 1 winding active"
    );

    // Frame 3 (stay at K=2, advance bones again): verify non-zero skeletal motion vectors on prefix!
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_shared_palettes(4, make_palettes(3.05, -0.35), vec![0, 1, 0, 1], Vec::new())
        .unwrap();
    let (px3, vel3) = step(&mut world);
    assert!(count_red_half(&px3, false) > 20);
    assert!(count_red_half(&px3, true) > 20);
    let moving_pixels = vel3.iter().filter(|v| v[0].abs() > 1e-3).count();
    assert!(
        moving_pixels > 20,
        "K=2 visible prefix must emit active skeletal motion vectors (got {moving_pixels})"
    );

    // Frame 4 (restore N=4, visible_count = None): continues smoothly with active poses!
    world.get_mut::<MultiMesh3d>(host).unwrap().visible_count = None;
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_shared_palettes(4, make_palettes(2.70, -0.1), vec![0, 1, 0, 1], Vec::new())
        .unwrap();
    let (px4, _) = step(&mut world);
    assert!(
        count_red_half(&px4, false) > 20,
        "restored N=4 inst 0 visible"
    );
    assert!(
        count_red_half(&px4, true) > 20,
        "restored N=4 inst 1 visible"
    );
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires native GPU"]
fn pre_skin_morph_compute_matches_cpu_reference_and_preserves_multi_host_isolation() {
    use nara_asset::model::{MeshMorphTarget, MorphDelta3d};
    use nara_core::Mat3;
    use nara_render_3d::clusters::skinning::PreSkinPass;
    use nara_render_core::gpu::{
        GpuComputeGraph,
        compute::deformed_pool::{DeformationKey, DeformedVertex},
        mesh_asset::MeshKey,
        readback_compute_buffer,
    };
    let gpu = request_gpu();
    let positions = [Vec3::ZERO, Vec3::X, Vec3::Y];
    let delta = Vec3::new(0.25, 0.5, -0.125);
    let mesh = MeshAsset::new(
        positions.to_vec(),
        vec![0, 1, 2],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 3]),
            tangents: Some(vec![Vec3::X.extend(-1.); 3]),
            skin: Some(vec![
                VertexSkin {
                    joints: [1, 2, 0, 0],
                    weights: [0.75, 0.25, 0., 0.]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap()
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Dense(vec![delta; 3])),
            normals: Some(MorphDelta3d::Sparse {
                indices: vec![1],
                values: vec![Vec3::Y],
            }),
            tangents: Some(MorphDelta3d::Dense(vec![Vec3::Y; 3])),
        }],
        vec![0.],
    )
    .unwrap();
    let mesh = MeshKey(Arc::new(mesh));
    let reflected = Mat4::from_scale_rotation_translation(
        Vec3::new(-1.3, 2., 0.8),
        Quat::from_rotation_y(0.2),
        Vec3::new(3., 1., 0.),
    );
    let positive = Mat4::from_scale_rotation_translation(
        Vec3::new(2., 1., 0.6),
        Quat::from_rotation_x(-0.4),
        Vec3::new(-2., 0., 1.),
    );
    let hosts = [
        [Mat4::IDENTITY, positive, Mat4::IDENTITY],
        [Mat4::IDENTITY, reflected, reflected],
    ]
    .map(|matrices| {
        let mut host = SkinnedMultiMesh3d::new(3).unwrap();
        host.palettes.set_unique_palettes(3, matrices, []).unwrap();
        host
    });
    let mut pass = nara_app::tasks::block_on(PreSkinPass::new(&gpu, 4096)).unwrap();
    let mut history = Vec::new();
    for frame in 0..2 {
        let mut graph = GpuComputeGraph::new();
        let mut ranges = Vec::new();
        for (index, host) in hosts.iter().enumerate() {
            let key = DeformationKey {
                mesh: mesh.clone(),
                lod: 0,
                palette_owner: index as u64 + 100,
                palette_generation: 1,
                palette_slot: host.palettes.instance_palette_slots()[0],
                morph_signature: 5,
                output_layout: 0,
                winding: index as u8,
            };
            assert_eq!(key.palette_slot, 0);
            let weight = [0.5, -0.25][frame];
            let allocation = nara_app::tasks::block_on(pass.record(
                &gpu,
                &mut graph,
                &key,
                host.palettes.matrices(),
                &[weight],
            ))
            .unwrap();
            assert_eq!(allocation.previous, history.get(index).cloned());
            ranges.push(allocation.current);
        }
        assert!(ranges[0].end <= ranges[1].start);
        let submission = graph.submit(&gpu).unwrap();
        pass.commit(submission.ticket()).unwrap();
        let bytes =
            readback_compute_buffer(&gpu, pass.output(), std::time::Duration::from_secs(10))
                .unwrap();
        for (spans, weight) in [(&ranges, [0.5, -0.25][frame]), (&history, 0.5)] {
            for (index, span) in spans.iter().enumerate() {
                // CPU oracle uses independent dense/sparse deltas and affine matrix operations.
                let (pose, sign) = if index == 0 {
                    (positive * 0.75 + Mat4::IDENTITY * 0.25, 1.)
                } else {
                    (reflected, -1.)
                };
                let linear = Mat3::from_mat4(pose);
                let normals = linear.inverse().transpose();
                let vertices: &[DeformedVertex] =
                    bytemuck::cast_slice(&bytes[span.start as usize..span.end as usize]);
                assert_eq!(vertices.len(), 3);
                for (i, v) in vertices.iter().enumerate() {
                    let xyz = pose.transform_point3(positions[i] + delta * weight);
                    let n = (normals
                        * (Vec3::Z + if i == 1 { Vec3::Y * weight } else { Vec3::ZERO }))
                    .normalize();
                    let t = (linear * (Vec3::X + Vec3::Y * weight)).normalize();
                    for (actual, expected) in [
                        (v.position, xyz.extend(0.)),
                        (v.normal, n.extend(0.)),
                        (v.tangent, t.extend(-sign)),
                    ] {
                        assert!(
                            Vec4::from_array(actual).abs_diff_eq(expected, 1e-4),
                            "host {index}, vertex {i}, got {actual:?}, expected {expected:?}"
                        );
                    }
                }
            }
        }
        history = ranges;
    }
}
