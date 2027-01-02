use std::mem::offset_of;

use nara_asset::{
    Assets, allocate_anonymous_handle,
    image::{ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{Color, Quat, Vec2, Vec3};
use nara_ecs::Schedule;
use nara_render_core::{RenderTarget, RenderViewId, ViewLoadOp, ViewportRect};
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use nara_render_3d::CameraProjection;

use super::*;

#[test]
fn capture_filters_hidden_and_invalid_decals_and_sorts_blend_order() {
    let mut world = World::new();
    let foreground = Decal3d {
        order: 4,
        ..Default::default()
    };
    let first = world.spawn(foreground).id();
    let last = world.spawn(foreground).id();
    let background = world.spawn(Decal3d::default()).id();
    world.spawn((foreground, InheritedVisibility::HIDDEN));
    world.spawn(Decal3d {
        half_extents: Vec3::ZERO,
        ..foreground
    });
    world.spawn(Decal3d {
        color: Color::TRANSPARENT,
        ..foreground
    });
    world.spawn(Decal3d {
        coverage: DecalCoverage3d::Box { feather: f32::NAN },
        ..foreground
    });

    let mut scene = DecalScene::default();
    let frustum = frustum_at(0.0);
    scene.capture(&world, std::iter::once((RenderLayers::DEFAULT, frustum)));
    let mut ties = [first.to_bits(), last.to_bits()];
    ties.sort_unstable();
    assert!(scene.items.iter().map(|item| item.order).eq([
        (0, background.to_bits()),
        (4, ties[0]),
        (4, ties[1]),
    ]));
    scene.capture(
        &World::new(),
        std::iter::once((RenderLayers::DEFAULT, frustum)),
    );
    assert!(!scene.has_for_view(&RenderLayers::DEFAULT.into(), &frustum));
}

#[test]
fn capture_requires_layers_and_frustum_of_the_same_view() {
    let mut world = World::new();
    let layer = RenderLayers::layer(3);
    let near = world.spawn(Decal3d::default()).id();
    let far = world
        .spawn((
            Decal3d::default(),
            layer,
            Transform::from_translation(Vec3::X * 4.0),
        ))
        .id();
    world.spawn((Decal3d::default(), layer));
    world.spawn((Decal3d::default(), RenderLayers::NONE));
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);

    let mut scene = DecalScene::default();
    let origin = frustum_at(0.0);
    let shifted = frustum_at(4.0);
    scene.capture(
        &world,
        [(RenderLayers::DEFAULT, origin), (layer, shifted)].into_iter(),
    );
    assert_eq!(scene.items.len(), 2);
    assert!(
        scene
            .items
            .iter()
            .any(|decal| decal.order.1 == near.to_bits())
    );
    assert!(
        scene
            .items
            .iter()
            .any(|decal| decal.order.1 == far.to_bits())
    );
    assert!(scene.has_for_view(&RenderLayers::DEFAULT.into(), &origin));
    assert!(scene.has_for_view(&layer.into(), &shifted));
    assert!(!scene.has_for_view(&layer.into(), &origin));
    assert!(!scene.has_for_view(&RenderLayers::DEFAULT.into(), &shifted));
}

#[test]
fn view_upload_applies_the_limit_after_frustum_culling_and_ordering() {
    let mut world = World::new();
    register_spatial(&mut world);
    for _ in 0..Decal3d::MAX_PER_FRAME {
        world.spawn((
            Decal3d {
                order: -2,
                ..Default::default()
            },
            Transform::from_translation(Vec3::X * 4.0),
        ));
    }
    let mut expected: Vec<_> = (0..=Decal3d::MAX_PER_FRAME)
        .map(|index| {
            let red = index as f32 / Decal3d::MAX_PER_FRAME as f32;
            let order = if index == Decal3d::MAX_PER_FRAME {
                -1
            } else {
                0
            };
            let entity = world
                .spawn(Decal3d {
                    color: Color::rgb(red, 0.0, 0.0),
                    order,
                    ..Default::default()
                })
                .id();
            ((order, entity.to_bits()), red)
        })
        .collect();
    expected.sort_unstable_by_key(|&(order, _)| order);
    expected.truncate(Decal3d::MAX_PER_FRAME);

    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    let mut scene = DecalScene::default();
    let view = orthographic_view_at(0.0);
    scene.capture(
        &world,
        [0.0, 4.0]
            .into_iter()
            .map(|x| (RenderLayers::DEFAULT, frustum_at(x))),
    );
    let mut gpu = GpuDecals::default();
    let layout = gpu
        .prepare(
            &scene,
            (
                &view,
                &RenderLayers::DEFAULT.into(),
                nara_render_3d::ViewJitter3d::default(),
            ),
            ViewFog::default(),
            false,
            wgpu::Backend::Vulkan,
            &wgpu::Limits::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(layout.decals.len(), 2_048 * size_of::<DecalData>());
    let uploaded = gpu.bytes[layout.decals]
        .as_chunks::<{ size_of::<DecalData>() }>()
        .0
        .iter()
        .map(|bytes| bytemuck::pod_read_unaligned::<DecalData>(bytes));
    assert!(
        uploaded
            .map(|data| data.color[0])
            .eq(expected.into_iter().map(|(_, red)| red))
    );

    scene.capture(&world, std::iter::empty());
    assert!(!scene.has_for_view(&RenderLayers::ALL.into(), &frustum_at(0.0)));
}

#[test]
fn each_view_uploads_its_own_decal_budget() {
    let mut world = World::new();
    let layer_a = RenderLayers::DEFAULT;
    let layer_b = RenderLayers::layer(3);
    for order in 0..Decal3d::MAX_PER_FRAME as i32 + 2 {
        world.spawn((
            Decal3d {
                order,
                ..Default::default()
            },
            layer_a,
        ));
    }
    let accent = [0.25, 0.5, 0.75, 1.0];
    world.spawn((
        Decal3d {
            color: Color::rgba(accent[0], accent[1], accent[2], accent[3]),
            order: Decal3d::MAX_PER_FRAME as i32 + 2,
            ..Default::default()
        },
        layer_b,
    ));
    let mut scene = DecalScene::default();
    let frustum = frustum_at(0.0);
    scene.capture(&world, [(layer_a, frustum), (layer_b, frustum)].into_iter());
    assert!(scene.has_for_view(&layer_b.into(), &frustum));

    let mut gpu = GpuDecals::default();
    let limits = wgpu::Limits::default();
    for (layers, count) in [(layer_a, Decal3d::MAX_PER_FRAME), (layer_b, 1)] {
        let view = orthographic_view_at(0.0);
        let layout = gpu
            .prepare(
                &scene,
                (
                    &view,
                    &layers.into(),
                    nara_render_3d::ViewJitter3d::default(),
                ),
                ViewFog::default(),
                false,
                wgpu::Backend::Vulkan,
                &limits,
            )
            .unwrap()
            .unwrap();
        assert_eq!(layout.decals.len(), count * size_of::<DecalData>());
        if layers == layer_b {
            let uploaded: DecalData = bytemuck::pod_read_unaligned(&gpu.bytes[layout.decals]);
            assert_eq!(uploaded.color, accent);
        }
    }
}

fn orthographic_view_at(x: f32) -> ExtractedView {
    let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
    ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::new(x, 0.0, 2.0)), viewport)
        .unwrap()
        .into(),
        order: 0,
        load: ViewLoadOp::Load,
    }
}

fn frustum_at(x: f32) -> DecalFrustum3d {
    let camera = Camera::new(orthographic_view_at(x).mapping_3d().unwrap()).unwrap();
    let origin = camera.relative_origin(None);
    DecalFrustum3d {
        origin,
        frustum: Frustum::from_clip_matrix(camera.relative_clip(origin)).unwrap(),
    }
}

#[test]
fn affine_projector_contains_all_corners_after_rotation_scale_and_shear() {
    let parent = Mat4::from_scale_rotation_translation(
        Vec3::new(3.0, 0.75, -1.5),
        Quat::from_rotation_x(0.41),
        Vec3::new(4.0, 0.25, -8.0),
    );
    let transform = parent * Mat4::from_quat(Quat::from_rotation_y(0.61));
    let settings = Decal3d {
        half_extents: Vec3::new(0.4, 0.7, 0.22),
        ..Default::default()
    };
    let projector = |transform| {
        Decal::new(
            Entity::PLACEHOLDER,
            settings,
            transform,
            RenderLayers::DEFAULT,
        )
    };
    let decal = projector(transform).unwrap();
    let [x_axis, y_axis, z_axis] = decal
        .data
        .local_from_center
        .map(|col| Vec3::from_slice(&col));
    let inverse = Mat3::from_cols(x_axis, y_axis, z_axis);
    for x in [-1.0, 1.0] {
        for y in [-1.0, 1.0] {
            for z in [-1.0, 1.0] {
                let local = Vec3::new(x, y, z);
                let world = transform.transform_point3(local * settings.half_extents);
                let offset = world - decal.bounds.center();
                assert!((inverse * offset).abs_diff_eq(local, 1e-5));
                assert!(offset.length() <= decal.bounds.radius() + 1e-6);
            }
        }
    }
    let singular = transform * Mat4::from_scale(Vec3::new(1.0, 1.0, 0.0));
    assert!(projector(singular).is_none());
    let extreme = Mat4::from_scale(Vec3::new(1.0, 1.0, f32::MIN_POSITIVE / 16.0));
    assert!(projector(extreme).is_none());
    let overflow = Mat4::from_scale(Vec3::splat(1.0e14));
    assert!(projector(overflow).is_none());
}

#[test]
fn view_upload_reconstructs_reverse_z_and_bins_only_overlapping_decals() {
    let viewport = ViewportRect::new(13, 17, 160, 90).unwrap();
    let world_from_camera =
        Mat4::from_rotation_translation(Quat::from_rotation_y(0.42), Vec3::new(3.0, -1.0, 8.0));
    let point = world_from_camera.transform_point3(Vec3::new(0.15, -0.12, -2.8));
    let settings = Decal3d {
        half_extents: Vec3::splat(0.12),
        ..Default::default()
    };
    let projector = |point, order, color, layers| {
        Decal::new(
            Entity::PLACEHOLDER,
            Decal3d {
                order,
                color,
                ..settings
            },
            Mat4::from_translation(point),
            layers,
        )
        .unwrap()
    };
    let scene = DecalScene {
        items: vec![
            projector(point, -9, Color::BLACK, RenderLayers::DEFAULT),
            projector(
                world_from_camera.transform_point3(Vec3::Z),
                0,
                Color::BLACK,
                RenderLayers::DEFAULT,
            ),
            projector(point, 1, Color::WHITE, RenderLayers::layer(3)),
            projector(point, 2, Color::WHITE, RenderLayers::DEFAULT),
        ],
        ..Default::default()
    };
    let mut gpu = GpuDecals::default();
    let limits = wgpu::Limits::default();
    for (projection, has_excluded_depth) in [
        (CameraProjection::default(), false),
        (
            CameraProjection::Orthographic {
                zoom: 1.0,
                height: 3.0,
                near: 0.2,
                far: 18.0,
            },
            true,
        ),
    ] {
        let view = ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: projection
                .view_mapping(world_from_camera, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Load,
        };
        let layout = gpu
            .prepare(
                &scene,
                (
                    &view,
                    &RenderLayers::DEFAULT.into(),
                    nara_render_3d::ViewJitter3d::default(),
                ),
                ViewFog::default(),
                has_excluded_depth,
                wgpu::Backend::Vulkan,
                &limits,
            )
            .unwrap()
            .unwrap();
        assert_eq!(gpu.data.len(), 2);
        assert_eq!(gpu.runs.len(), 1);
        let clusters = gpu.runs[0].clusters.clone();
        let alignment = limits.min_storage_buffer_offset_alignment as usize;
        assert!(layout.decals.start.is_multiple_of(alignment));
        assert!(clusters.start.is_multiple_of(alignment));
        let records: [DecalData; 2] = bytemuck::pod_read_unaligned(&gpu.bytes[layout.decals]);
        assert_eq!(records[0].color, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(records[1].color, [1.0, 1.0, 1.0, 1.0]);

        let uniform: DecalView = bytemuck::pod_read_unaligned(&gpu.bytes[layout.view]);
        assert_eq!(uniform.has_excluded_depth, u32::from(has_excluded_depth));
        let raster = view.world_to_viewport_3d(point).unwrap();
        let [x, y, width, height] = uniform.viewport.map(|value| value as f32);
        let uv = (raster.truncate() - Vec2::new(x, y)) / Vec2::new(width, height);
        let ndc = uv * Vec2::new(2.0, -2.0) + Vec2::new(-1.0, 1.0);
        let world =
            Mat4::from_cols_array_2d(&uniform.clip_to_relative) * ndc.extend(raster.z).extend(1.0);
        let world = world.truncate() / world.w + world_from_camera.w_axis.truncate();
        assert!(point.abs_diff_eq(world, 2e-5));

        let words: Vec<u32> = gpu.bytes[clusters]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u32::from_ne_bytes(*bytes))
            .collect();
        let header = words[0] as usize;
        assert_eq!(header, 16 * 9 * 24 + 1);
        let nonempty = words[..header].windows(2).filter(|run| run[0] != run[1]);
        assert!(nonempty.clone().count() > 0);
        assert!(nonempty.clone().count() < header - 1);
        for run in nonempty {
            assert_eq!(&words[run[0] as usize..run[1] as usize], &[0, 1]);
        }
    }
}

#[test]
fn projected_decals_preserve_depth_clusters_scissor_and_fog_at_large_origins() {
    let viewport = ViewportRect::new(7, 13, 192, 128).unwrap();
    let center = Vec3::new(0.125, 0.0625, -0.5);
    let upload = |origin: Vec3, far| {
        let projection = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.05,
            far,
        };
        let mapping = projection
            .view_mapping(Mat4::from_translation(origin), viewport)
            .unwrap();
        let view = ExtractedView {
            viewport,
            mapping: mapping.into(),
            ..orthographic_view_at(0.0)
        };
        let decal = Decal::new(
            Entity::PLACEHOLDER,
            Decal3d {
                half_extents: Vec3::new(0.02, 0.015, 0.00025),
                ..Default::default()
            },
            Mat4::from_translation(origin + center),
            RenderLayers::DEFAULT,
        )
        .unwrap();
        let scene = DecalScene {
            items: vec![decal],
            ..Default::default()
        };
        let mut gpu = GpuDecals::default();
        let mut fog = [[0.0f32; 4]; 5];
        fog[0] = [0.1, 0.2, 0.3, 2.0];
        fog[1] = [origin.y - 0.25, 0.5, 0.2, 0.0];
        fog[4] = Camera::new(mapping)
            .unwrap()
            .near_center
            .extend(1.5)
            .to_array();
        let jitter = ViewJitter3d {
            current_ndc: Vec2::new(0.003, -0.002),
            ..Default::default()
        };
        let layout = gpu
            .prepare(
                &scene,
                (&view, &RenderLayers::DEFAULT.into(), jitter),
                bytemuck::cast(fog),
                false,
                wgpu::Backend::Vulkan,
                &wgpu::Limits::default(),
            )
            .unwrap()
            .unwrap();
        let uniform: DecalView = bytemuck::pod_read_unaligned(&gpu.bytes[layout.view]);
        let relative_clip = jitter.raster_clip(Camera::new(mapping).unwrap().relative_clip(origin));
        let projected = relative_clip.project_point3(center);
        let recovered =
            Mat4::from_cols_array_2d(&uniform.clip_to_relative).project_point3(projected);
        assert!(recovered.abs_diff_eq(center, 1e-6));
        assert_eq!(gpu.data[0].center, center.extend(1.0).to_array());
        let packed: [[f32; 4]; 7] = bytemuck::cast(uniform.fog_camera);
        assert_eq!(packed[3][0], -0.25);
        assert!((packed[6][2] + 0.05).abs() < 1e-6);
        assert_eq!(packed[6][3], 1.5);
        let cluster: [[f32; 4]; 3] = bytemuck::cast(uniform.cluster);
        assert_eq!(cluster[1][..3], packed[6][..3]);
        assert!(gpu.runs[0].clusters.len() > (16 * 9 * 24 + 1) * 4);
        (gpu.runs[0].scissor, gpu.bytes)
    };
    for far in [Some(64.0), None] {
        let reference = upload(Vec3::ZERO, far);
        for origin in [
            Vec3::new(100_000.0, 250.25, -100_000.0),
            Vec3::splat(1_000_000.0),
        ] {
            let shifted = upload(origin, far);
            assert_eq!(shifted.0, reference.0);
            assert!(
                shifted.1 == reference.1,
                "decal upload changed at {origin:?}, far={far:?}"
            );
        }
    }
}

#[test]
fn texture_runs_keep_visible_blend_order_and_share_identical_content() {
    let mut world = World::new();
    let texture = allocate_anonymous_handle::<ImageAsset>().unwrap();
    let alias = allocate_anonymous_handle::<ImageAsset>().unwrap();
    let missing = allocate_anonymous_handle::<ImageAsset>().unwrap();
    let pixel = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255, 0, 0, 255],
    )
    .unwrap();
    let mut images = world.get_resource_or_init::<Assets<ImageAsset>>();
    images.insert(texture, pixel.clone());
    images.insert(alias, pixel);
    let green = allocate_anonymous_handle::<ImageAsset>().unwrap();
    images.insert(
        green,
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![0, 255, 0, 255, 0, 255, 0, 255],
        )
        .unwrap(),
    );
    for (order, (layers, image)) in [
        (RenderLayers::DEFAULT, Some(texture)),
        (RenderLayers::layer(3), None),
        (RenderLayers::DEFAULT, Some(alias)),
        (RenderLayers::DEFAULT, Some(missing)),
        (RenderLayers::DEFAULT, Some(green)),
        (RenderLayers::DEFAULT, Some(texture)),
    ]
    .into_iter()
    .enumerate()
    {
        world.spawn((
            Decal3d {
                order: order as i32,
                ..Default::default()
            },
            layers,
            DecalMaterial3d {
                texture: image.map(Into::into),
            },
        ));
    }

    let frustum = frustum_at(0.0);
    let mut scene = DecalScene::default();
    scene.capture(&world, std::iter::once((RenderLayers::ALL, frustum)));
    let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
    let view = ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport,
        mapping: CameraProjection::default()
            .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Load,
    };
    let mut gpu = GpuDecals::default();
    assert!(
        gpu.prepare(
            &scene,
            (
                &view,
                &RenderLayers::DEFAULT.into(),
                nara_render_3d::ViewJitter3d::default()
            ),
            ViewFog::default(),
            false,
            wgpu::Backend::Vulkan,
            &wgpu::Limits::default(),
        )
        .unwrap()
        .is_some()
    );
    assert!(gpu.data.iter().map(|data| data.flags).eq([1, 1, 0, 1, 1]));
    assert!(gpu.data.iter().map(|d| d.layer).eq([0, 0, 0, 1, 0]));
    assert_eq!(gpu.data[0].uv_rect, [0., 0., 0.5, 1.]);
    assert_eq!(gpu.data[3].uv_rect, [0., 0., 1., 1.]);
    assert_eq!(gpu.data[4].uv_rect, gpu.data[0].uv_rect);
    assert_eq!(gpu.runs.len(), 1);
    for (run, expected) in gpu.runs.iter().zip([&[0, 1, 2, 3, 4][..]]) {
        let words: Vec<u32> = gpu.bytes[run.clusters.clone()]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u32::from_ne_bytes(*bytes))
            .collect();
        let matches = words[..words[0] as usize]
            .windows(2)
            .filter(|window| window[0] != window[1]);
        assert!(matches.clone().count() > 0);
        for window in matches {
            assert_eq!(&words[window[0] as usize..window[1] as usize], expected);
        }
    }
    let limits = wgpu::Limits {
        max_texture_array_layers: 1,
        ..Default::default()
    };
    gpu.prepare(
        &scene,
        (&view, &RenderLayers::DEFAULT.into(), Default::default()),
        ViewFog::default(),
        false,
        wgpu::Backend::Vulkan,
        &limits,
    )
    .unwrap()
    .unwrap();
    assert_eq!(gpu.runs.len(), 3);
    assert!(gpu.data.iter().all(|record| record.layer == 0));
}

#[test]
fn shader_bindings_match_the_packed_view_and_decal_records() {
    let capabilities = naga::valid::Capabilities::all();
    check_shader_bindings(DECALS(), false, capabilities);
    check_shader_bindings(DECALS(), true, capabilities);
}

#[test]
fn single_sample_decals_validate_without_multisampled_shading() {
    use naga::valid::Capabilities;
    let wgsl = DECALS_1X();
    assert!(!wgsl.contains("texture_depth_multisampled_2d"));
    check_shader_bindings(
        wgsl,
        false,
        Capabilities::all() - Capabilities::MULTISAMPLED_SHADING,
    );
}

fn check_shader_bindings(wgsl: &str, multisampled: bool, capabilities: naga::valid::Capabilities) {
    let module = naga::front::wgsl::parse_str(wgsl).unwrap();
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), capabilities)
        .validate(&module)
        .unwrap();
    let entry = if multisampled {
        "fs_decals_msaa"
    } else {
        "fs_decals"
    };
    let usage = info.get_entry_point(
        module
            .entry_points
            .iter()
            .position(|ep| ep.name == entry)
            .unwrap(),
    );
    assert_eq!(
        module
            .global_variables
            .iter()
            .filter(|(handle, _)| !usage[*handle].is_empty())
            .count(),
        7
    );
    let binding = |index| {
        module
            .global_variables
            .iter()
            .filter(|(handle, _)| !usage[*handle].is_empty())
            .find_map(|(_, var)| {
                var.binding
                    .as_ref()
                    .is_some_and(|binding| binding.group == 0 && binding.binding == index)
                    .then_some(var)
            })
            .unwrap()
    };
    let check_struct = |ty: naga::Handle<naga::Type>, size, offsets: &[usize]| {
        let naga::TypeInner::Struct { members, span } = &module.types[ty].inner else {
            panic!("decal records must be WGSL structs");
        };
        assert_eq!(*span as usize, size);
        assert!(
            members
                .iter()
                .map(|member| member.offset as usize)
                .eq(offsets.iter().copied())
        );
    };
    let uniform = binding(0);
    assert_eq!(uniform.space, naga::AddressSpace::Uniform);
    check_struct(
        uniform.ty,
        size_of::<DecalView>(),
        &[
            offset_of!(DecalView, clip_to_relative),
            offset_of!(DecalView, viewport),
            offset_of!(DecalView, cluster),
            offset_of!(DecalView, fog_camera),
            offset_of!(DecalView, has_excluded_depth),
        ],
    );
    for index in [1, 4] {
        assert!(matches!(
            module.types[binding(index).ty].inner,
            naga::TypeInner::Image {
                dim: naga::ImageDimension::D2,
                arrayed: false,
                class: naga::ImageClass::Depth { multi },
            } if multi == multisampled
        ));
    }
    let records = binding(2);
    assert_eq!(
        records.space,
        naga::AddressSpace::Storage {
            access: naga::StorageAccess::LOAD
        }
    );
    let naga::TypeInner::Array { base, stride, .. } = module.types[records.ty].inner else {
        panic!("decal records must be in a WGSL array");
    };
    assert_eq!(stride, 128);
    assert_eq!(stride as usize, size_of::<DecalData>());
    let offsets = [
        offset_of!(DecalData, local_from_center),
        offset_of!(DecalData, center),
        offset_of!(DecalData, color),
        offset_of!(DecalData, feather),
        offset_of!(DecalData, elliptical),
        offset_of!(DecalData, layer),
        offset_of!(DecalData, flags),
        offset_of!(DecalData, uv_rect),
        offset_of!(DecalData, angle_fade),
        offset_of!(DecalData, distance_fade),
    ];
    assert_eq!(offsets, [0, 48, 64, 80, 84, 88, 92, 96, 112, 120]);
    check_struct(base, size_of::<DecalData>(), &offsets);
    let indices = binding(3);
    assert_eq!(indices.space, records.space);
    assert!(matches!(
        module.types[indices.ty].inner,
        naga::TypeInner::Array { stride: 4, .. }
    ));
    assert!(matches!(
        module.types[binding(5).ty].inner,
        naga::TypeInner::Image {
            dim: naga::ImageDimension::D2,
            arrayed: true,
            class: naga::ImageClass::Sampled {
                kind: naga::ScalarKind::Float,
                multi: false,
            },
        }
    ));
    assert!(matches!(
        module.types[binding(6).ty].inner,
        naga::TypeInner::Sampler { comparison: false }
    ));
}

#[test]
fn decal_storage_checks_both_binding_and_aligned_buffer_limits() {
    for (binding, buffer) in [(95, 1024), (96, 351)] {
        let limits = wgpu::Limits {
            max_storage_buffer_binding_size: binding,
            max_buffer_size: buffer,
            min_storage_buffer_offset_alignment: 256,
            ..Default::default()
        };
        let mut bytes = vec![0; 4];
        assert!(matches!(
            append_storage(&mut bytes, &[0; 96], &limits),
            Err(WgpuRenderError::Capacity(_))
        ));
        assert_eq!(bytes.len(), 4);
    }
}

#[test]
fn draw_groups_release_earlier_runs_when_a_later_upload_fails() {
    let mut storage = Vec::new();
    let reference = std::sync::Arc::new(());
    for error in [WgpuRenderError::TargetsBusy, CAPACITY] {
        let result = (|| -> Result<(), WgpuRenderError> {
            let scratch = DrawGroups(&mut storage);
            scratch.0.push(reference.clone());
            Err(error)?
        })();
        assert!(result.is_err());
        assert_eq!(std::sync::Arc::strong_count(&reference), 1);
        assert!(storage.is_empty());
        assert!(storage.capacity() > 0);
    }
}

#[test]
fn two_full_views_keep_all_alternating_decal_runs_until_idle() {
    let mut world = World::new();
    let image = allocate_anonymous_handle::<ImageAsset>().unwrap();
    world.get_resource_or_init::<Assets<ImageAsset>>().insert(
        image,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255; 4],
        )
        .unwrap(),
    );
    for order in 0..2048 {
        let mut entity = world.spawn(Decal3d {
            order,
            ..Default::default()
        });
        if order % 2 == 0 {
            entity.insert(DecalMaterial3d::from_image(image));
        }
    }
    let mut scene = DecalScene::default();
    scene.capture(
        &world,
        std::iter::once((RenderLayers::ALL, frustum_at(0.0))),
    );
    let mut gpu = GpuDecals::default();
    let mut cache = common::group_cache();
    let mut keys = Vec::new();
    for x in [0.0, 0.1] {
        let view = orthographic_view_at(x);
        gpu.prepare(
            &scene,
            (&view, &RenderLayers::DEFAULT.into(), Default::default()),
            ViewFog::default(),
            false,
            wgpu::Backend::Vulkan,
            &wgpu::Limits::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(gpu.runs.len(), 1);
        for run in &gpu.runs {
            let key = ((view.id, run.clusters.clone()), [None; 3]);
            cache.optional(key.0.clone(), key.1, || keys.len());
            keys.push(key);
        }
    }
    assert_eq!(cache.len(), 2);
    for (index, key) in keys.iter().enumerate() {
        assert_eq!(
            cache.optional(key.0.clone(), key.1, || panic!("active run evicted")),
            index
        );
    }
    cache.begin_frame();
    cache.begin_frame();
    assert_eq!(cache.len(), 2);
}

#[test]
fn lit_snapshot_keeps_world_bounds_and_resolves_subframes_before_view_culling() {
    let mut world = World::new();
    let d = Decal3d {
        mode: crate::DecalMode3d::ClusteredLitPbr,
        uv_rect: nara_core::Vec4::new(0.25, 0.25, 0.5, 0.5),
        flipbook: Some(crate::DecalFlipbook3d {
            columns: 2,
            rows: 2,
            first_frame: 1,
            frame_count: 3,
            frames_per_second: 1.,
            looping: true,
        }),
        order: 7,
        ..Default::default()
    };
    let id = world
        .spawn((
            d,
            RenderLayers::layer(3),
            crate::DecalPbrMaterial3d {
                roughness: 0.7,
                ..Default::default()
            },
        ))
        .id();
    let mut scene = DecalScene::default();
    scene.capture(&world, std::iter::empty());
    assert_eq!(scene.lit.items.len(), 1);
    let item = &scene.lit.items[0];
    assert_eq!((item.entity, item.order, item.roughness), (id, 7, 0.7));
    assert_eq!(item.layers, RenderLayers::layer(3));
    assert_eq!(item.uv_rect.to_array(), [0.5, 0.25, 0.25, 0.25]);
    assert_eq!(frame_rect(d, 2.).to_array(), [0.5, 0.5, 0.25, 0.25]);
    assert!(scene.items.is_empty());
}

#[test]
fn projected_page_budgets_include_gl_padding() {
    let limits = wgpu::Limits {
        max_texture_array_layers: 6,
        ..Default::default()
    };
    use wgpu::Backend::{Gl, Vulkan};
    assert_eq!(page_layers(Gl, [1, 1], 0), 2);
    assert_eq!(page_layers(Gl, [2, 1], 1), 2);
    assert!(page_fits(Gl, [2, 1], 6, &limits));
    assert!(!page_fits(Gl, [2, 2], 6, &limits));
    assert!(page_fits(Vulkan, [2, 2], 6, &limits));
    assert!(!page_fits(Gl, [4096, 4096], 1, &limits));
    assert!(page_fits(Vulkan, [4096, 4096], 1, &limits));
}
#[test]
fn shipping_decal_bc4_bc7_decode_without_white_fallback() {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    let mut bc7 = vec![0; 16];
    bc7[0] = 0x40; // Mode 6, transparent black.
    for (format, bytes) in [(ImageFormat::Bc4, vec![0; 8]), (ImageFormat::Bc7, bc7)] {
        let image = ImageAsset::new(
            ImageExtent::new(4, 4),
            format,
            ImageColorSpace::Linear,
            bytes,
        )
        .unwrap();
        let pixels = decal_pixels(&image);
        assert_eq!(pixels.pixels.len(), 16);
        assert!(pixels.pixels.iter().all(|p| p[0] == 0));
    }
}

#[test]
fn projected_decal_missing_base_mip_uses_opaque_white() {
    use nara_asset::image::{
        ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFlags, ImageFormat,
        ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
    };
    struct Missing;
    impl ImageMipProvider for Missing {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            Err(ImageMipLoadError::Decode {
                level,
                message: "missing mip".into(),
            })
        }
    }
    let extent = ImageExtent::new(2, 2);
    let format = ImageFormat::Rgba8;
    let color = ImageColorSpace::Linear;
    let flags = ImageFlags::empty();
    let hash =
        ImageContentHash::for_streamable(extent, format, color, flags, 2, [0; 32], b"missing");
    let image = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent,
            format,
            color,
            flags,
            2,
            1,
            hash,
            vec![0; 4],
            std::sync::Arc::new(Missing),
        )
        .unwrap(),
    );
    assert!(image.materialize_base_rgba8().is_err());
    assert_eq!(decal_pixels(&image).pixels, [[0x3c00; 4]; 4]);
}

#[test]
fn restricted_decal_prewarm_and_runtime_reject_before_shader_creation() {
    use nara_render_3d::{EffectPsoContext3d, EffectPsoView3d, PsoPrewarmOutcome};
    for (storage, bindings) in [(1, 32), (8, 6)] {
        let (device, _) = wgpu::Device::noop(&wgpu::DeviceDescriptor {
            required_limits: wgpu::Limits {
                max_storage_buffers_per_shader_stage: storage,
                max_storage_buffers_in_vertex_stage: storage,
                max_storage_buffers_in_fragment_stage: storage,
                max_bindings_per_bind_group: bindings,
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            device.limits().max_storage_buffers_per_shader_stage,
            storage
        );
        let ctx = EffectPsoContext3d {
            device: &device,
            per_sample_shading: false,
            pipeline_cache: None,
            scene_lighting_layout: None,
            allow_dispatch: true,
        };
        let view = EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: None,
            sample_count: 1,
        };
        let mut decals = GpuDecals::default();
        assert!(matches!(
            decals.prewarm(&ctx, view),
            PsoPrewarmOutcome::Unsupported
        ));
        assert!(decals.gpu.is_none());
        assert!(matches!(
            decals.pipeline(
                &ctx,
                (&device).into(),
                (view.color_format, view.sample_count),
                1
            ),
            Err(WgpuRenderError::PipelineRequirements { .. })
        ));
        assert!(decals.gpu.is_none());
    }
}

#[test]
fn rejects_nonfinite_decal_fades() {
    use nara_render_data_3d::{DecalAngleFade3d, DecalDistanceFade3d};
    for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for (start, end) in [(invalid, 1.), (0., invalid)] {
            for decal in [
                Decal3d {
                    angle_fade: Some(DecalAngleFade3d {
                        start_radians: start,
                        end_radians: end,
                    }),
                    ..Default::default()
                },
                Decal3d {
                    distance_fade: Some(DecalDistanceFade3d { start, end }),
                    ..Default::default()
                },
            ] {
                assert!(
                    Decal::new(
                        Entity::PLACEHOLDER,
                        decal,
                        Mat4::IDENTITY,
                        RenderLayers::DEFAULT
                    )
                    .is_none()
                );
            }
        }
    }
}
#[test]
fn auxiliary_view_preserves_primary_decal_counts() {
    let d = DecalDiagnostics::default();
    let target = RenderTarget::PrimaryWindow;
    let [main, aux] = [(); 2].map(|_| RenderViewId::try_acquire().unwrap());
    d.publish(
        target,
        main,
        DecalStats {
            visible: 7,
            ..Default::default()
        },
    );
    d.publish(target, aux, DecalStats::default());
    assert_eq!(d.view(target, main).unwrap().visible, 7);
    assert_eq!(d.view(target, aux).unwrap().visible, 0);
}

#[test]
fn oversized_decal_preserves_tint_and_uploads_camera_relative_center() {
    let x = 65536.;
    let view = orthographic_view_at(x);
    let mut decal = Decal::new(
        Entity::PLACEHOLDER,
        Decal3d::default(),
        Mat4::from_translation(Vec3::X * (x + 0.25)),
        RenderLayers::DEFAULT,
    )
    .unwrap();
    decal.image = Some(
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255; 8],
        )
        .unwrap(),
    );
    let scene = DecalScene {
        items: vec![decal],
        ..Default::default()
    };
    let mut gpu = GpuDecals::default();
    gpu.prepare(
        &scene,
        (&view, &RenderLayers::DEFAULT.into(), Default::default()),
        ViewFog::default(),
        false,
        wgpu::Backend::Vulkan,
        &wgpu::Limits {
            max_texture_dimension_2d: 1,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(gpu.stats.oversized_textures, 1);
    assert_eq!(gpu.data[0].flags, 0);
    assert_eq!(gpu.data[0].center, [0.25, 0., -2., 1.]);
    assert_eq!(gpu.data[0].color, scene.items[0].data.color);
}

#[test]
fn orthographic_decal_upload_matches_origin_at_one_thousand_kilometers() {
    let prepare_at = |x: f32| {
        let view = orthographic_view_at(x);
        let decal = Decal::new(
            Entity::PLACEHOLDER,
            Decal3d::default(),
            Mat4::from_translation(Vec3::X * (x + 0.25)),
            RenderLayers::DEFAULT,
        )
        .unwrap();
        let scene = DecalScene {
            items: vec![decal],
            ..Default::default()
        };
        let mut gpu = GpuDecals::default();
        gpu.prepare(
            &scene,
            (&view, &RenderLayers::DEFAULT.into(), Default::default()),
            ViewFog::default(),
            false,
            wgpu::Backend::Vulkan,
            &wgpu::Limits::default(),
        )
        .unwrap()
        .unwrap();
        gpu.bytes
    };
    let origin = prepare_at(0.0);
    for x in [100_000.0_f32, 1_000_000.0_f32] {
        assert_eq!(prepare_at(x), origin, "orthographic decal upload at x={x}");
    }
}
