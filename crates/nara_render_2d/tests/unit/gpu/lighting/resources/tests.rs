use super::*;
use crate::shader::builtin::LIGHTING_2D;
use std::mem::{offset_of, size_of};

#[test]
fn storage_and_uniform_layouts_match_rust_packing() {
    for (source, name, size, offsets) in [
        (
            LIGHTING_2D(),
            "Lighting",
            size_of::<LightingUniform>(),
            &[
                0,
                offset_of!(LightingUniform, world_to_clip),
                offset_of!(LightingUniform, viewport),
                offset_of!(LightingUniform, field),
                offset_of!(LightingUniform, ambient),
                offset_of!(LightingUniform, light_count),
                offset_of!(LightingUniform, field_extent),
                offset_of!(LightingUniform, directional_count),
                offset_of!(LightingUniform, gi_intensity),
                offset_of!(LightingUniform, snap),
            ][..],
        ),
        (
            LIGHTING_2D(),
            "DirectLight",
            size_of::<GpuLight>(),
            &[
                0,
                offset_of!(GpuLight, radius),
                offset_of!(GpuLight, source_radius),
                offset_of!(GpuLight, radiance),
                offset_of!(GpuLight, height),
                offset_of!(GpuLight, cone),
                offset_of!(GpuLight, influence),
                offset_of!(GpuLight, falloff),
                offset_of!(GpuLight, cookie_rect),
                offset_of!(GpuLight, cookie_uv),
                offset_of!(GpuLight, cookie_basis),
            ][..],
        ),
    ] {
        let shader = naga::front::wgsl::parse_str(source).unwrap();
        let types = shader
            .types
            .iter()
            .map(|(_, ty)| ty)
            .find(|ty| {
                ty.name.as_ref().is_some_and(|type_name| {
                    type_name == name || type_name.ends_with(&format!("_{name}"))
                })
            })
            .unwrap();
        let naga::TypeInner::Struct { span, members } = &types.inner else {
            panic!("expected a WGSL struct for {name}");
        };
        assert_eq!(*span as usize, size, "{name}");
        assert_eq!(
            members
                .iter()
                .map(|member| member.offset as usize)
                .collect::<Vec<_>>(),
            offsets,
            "{name}"
        );
    }
}

#[test]
fn field_identity_ignores_lighting_but_tracks_geometry_bounds_and_resolution() {
    let data = || ViewData {
        gi: None,
        uniform: LightingUniform::zeroed(),
        lights: vec![],
        contours: ContourArena::from_contours(&[&[Vec2::ZERO, Vec2::X, Vec2::Y]]),
        tile_bytes: 4,
        tier: LightingTier::Tiled,
        casters: vec![],
        cookies: CookiePlan::default(),
    };
    let base = data();
    let mut other = data();
    other.uniform.ambient = [0.5; 3];
    other.lights.push(GpuLight::zeroed());
    assert!(base.same_field(&other));
    other.contours.vertices[1].x += 1.;
    assert!(!base.same_field(&other));
    let mut moved = data();
    moved.uniform.field[0] = 1.;
    assert!(!base.same_field(&moved));
    let mut resized = data();
    resized.uniform.field_extent = [16, 16];
    assert!(!base.same_field(&resized));
}

#[test]
fn full_light_budget_fits_core_storage_and_shader_tile_stride() {
    let limits = wgpu::Limits::default();
    let axis = 8192;
    let grid = tile_grid(ViewportRect::new(0, 0, axis, axis).unwrap());
    let masks = u64::from(grid[0]) * u64::from(grid[1]) * u64::from(TILE_WORDS) * 4;
    assert_eq!(masks, 32 * 1024 * 1024);
    for size in [masks, (MAX_LIGHTS_2D * size_of::<GpuLight>()) as u64] {
        assert!(
            size <= limits
                .max_storage_buffer_binding_size
                .min(limits.max_buffer_size)
        );
    }
    let shader = include_str!("../../../../../shaders/render2d/lighting_data.wesl");
    assert!(shader.contains(&format!("const WORDS_PER_TILE = {TILE_WORDS}u;")));
}

#[test]
fn tiled_view_preflight_checks_tile_mask_bvh_and_dispatch_capacity() {
    let viewport = ViewportRect::new(0, 0, 8192, 8192).unwrap();
    let small = ViewportRect::new(0, 0, 64, 64).unwrap();
    let single_tile = ViewportRect::new(0, 0, 16, 16).unwrap();
    let mut world = nara_ecs::World::new();
    let entity = world
        .spawn((
            crate::lighting::LightOccluder2d::default(),
            nara_scene::spatial::InheritedVisibility::VISIBLE,
        ))
        .id();
    let caster = ExtractedLightOccluder2d::for_entity(&world, entity).unwrap();
    let geometry = vec![caster; 16];
    let limits = wgpu::Limits {
        max_storage_buffer_binding_size: 1024,
        ..Default::default()
    };
    assert!(tiled_view_fits(&limits, single_tile, None, 1, 0, &[]));
    assert!(!tiled_view_fits(&limits, small, None, 1, 0, &[]));
    assert!(!tiled_view_fits(&limits, small, None, 0, 1, &geometry));
    assert!(!tiled_view_fits(&limits, viewport, None, 1, 0, &[]));
    let dispatch_limited = wgpu::Limits {
        max_compute_workgroups_per_dimension: 3,
        ..Default::default()
    };
    assert!(!tiled_view_fits(&dispatch_limited, small, None, 1, 0, &[]));
    assert!(tiled_view_fits(&dispatch_limited, small, None, 0, 1, &[]));
}

#[test]
fn raster_record_rows_reuse_the_high_water_allocation() {
    let extent = |height| wgpu::Extent3d {
        width: GEOMETRY_RECORD_WIDTH,
        height,
        depth_or_array_layers: 1,
    };
    assert!(RecordTexture::needs_growth(None, extent(1)));
    assert!(RecordTexture::needs_growth(Some(extent(1)), extent(2)));
    assert!(!RecordTexture::needs_growth(Some(extent(2)), extent(1)));
    assert!(!RecordTexture::needs_growth(Some(extent(2)), extent(2)));
    assert!(RecordTexture::needs_growth(Some(extent(2)), extent(3)));
}

#[test]
fn contour_arena_and_view_data_capture_into_preserve_capacities_across_frames() {
    use nara_core::Mat3;
    use nara_ecs::{Schedule, World};
    use nara_render_core::{RenderTarget, RenderViewId, ViewMapping2d};
    use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.spawn((
        crate::lighting::PointLight2d::default().with_radius(20.0),
        Transform::from_xy(-2.0, 0.0),
    ));
    world.spawn((
        crate::lighting::DirectionalLight2d::default(),
        Transform::default(),
    ));
    let pentagon = crate::lighting::LightOccluderShape2d::polygon(
        (0..5)
            .map(|i| Vec2::from_angle(std::f32::consts::TAU * i as f32 / 5.0))
            .collect(),
    )
    .unwrap();
    world.spawn((
        crate::lighting::LightOccluder2d::default(),
        pentagon,
        Transform::from_xy(0.5, 0.0),
    ));
    world.spawn((
        crate::lighting::LightOccluder2d::rect(Vec2::splat(1.0)),
        Transform::from_xy(1.5, 0.5).with_rotation_z(0.5),
    ));
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);

    let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        viewport,
        ViewMapping2d::orthographic(Mat3::IDENTITY, 10.0, viewport).unwrap(),
        0,
        None,
    );
    let snapshot = crate::lighting::capture_view_lighting_2d(&world, &view).unwrap();
    let grid = ShadowGrid::for_view(&view, &snapshot).unwrap();

    let mut staging = ViewData::default();
    let mut scratch = ViewCaptureScratch::default();
    ViewData::capture_into(
        &mut staging,
        &mut scratch,
        &view,
        &snapshot,
        Some(grid),
        LightingTier::Tiled,
        8192,
    )
    .unwrap();

    assert_eq!(staging.contours.iter().count(), 2);
    assert_eq!(staging.contours.offsets.len(), 3);
    assert_eq!(staging.contours.vertices.len(), 9);
    let warmed_lights_cap = staging.lights.capacity();
    let warmed_casters_cap = staging.casters.capacity();
    let warmed_contour_caps = staging.contours.capacities();
    let warmed_ordered_cap = scratch.ordered.capacity();
    let warmed_dir_cap = scratch.directionals.capacity();
    let lights_ptr = staging.lights.as_ptr();
    let casters_ptr = staging.casters.as_ptr();
    let contour_verts_ptr = staging.contours.vertices.as_ptr();
    let contour_offs_ptr = staging.contours.offsets.as_ptr();

    // Steady-state recaptures reuse every backing buffer with zero reallocations.
    for _ in 0..4 {
        ViewData::capture_into(
            &mut staging,
            &mut scratch,
            &view,
            &snapshot,
            Some(grid),
            LightingTier::Tiled,
            8192,
        )
        .unwrap();
        assert_eq!(staging.lights.capacity(), warmed_lights_cap);
        assert_eq!(staging.casters.capacity(), warmed_casters_cap);
        assert_eq!(staging.contours.capacities(), warmed_contour_caps);
        assert_eq!(scratch.ordered.capacity(), warmed_ordered_cap);
        assert_eq!(scratch.directionals.capacity(), warmed_dir_cap);
        assert_eq!(staging.lights.as_ptr(), lights_ptr);
        assert_eq!(staging.casters.as_ptr(), casters_ptr);
        assert_eq!(staging.contours.vertices.as_ptr(), contour_verts_ptr);
        assert_eq!(staging.contours.offsets.as_ptr(), contour_offs_ptr);
    }

    // Swapping between stored and staging ViewData recycles both slots' buffers across dirty frames.
    let mut stored = ViewData::default();
    ViewData::capture_into(
        &mut stored,
        &mut scratch,
        &view,
        &snapshot,
        Some(grid),
        LightingTier::Tiled,
        8192,
    )
    .unwrap();
    let stored_contour_ptr = stored.contours.vertices.as_ptr();
    std::mem::swap(&mut stored, &mut staging);
    ViewData::capture_into(
        &mut staging,
        &mut scratch,
        &view,
        &snapshot,
        Some(grid),
        LightingTier::Tiled,
        8192,
    )
    .unwrap();
    assert_eq!(staging.contours.vertices.as_ptr(), stored_contour_ptr);
    assert!(stored == staging);
}

#[test]
fn view_data_clear_retained_handles_drops_arc_payloads_while_preserving_capacities() {
    use std::sync::Arc;

    use nara_asset::{
        Assets, allocate_anonymous_handle,
        image::{
            ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFlags, ImageFormat,
            ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
        },
    };
    use nara_core::Mat3;
    use nara_ecs::{Schedule, World};
    use nara_render_core::{RenderTarget, RenderViewId, ViewMapping2d};
    use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

    struct TrackedMipProvider {
        _token: Arc<()>,
    }

    impl ImageMipProvider for TrackedMipProvider {
        fn load_mip(&self, _level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            Ok(vec![255; 16 * 16 * 4])
        }
    }

    let cookie_token = Arc::new(());
    let cookie_weak = Arc::downgrade(&cookie_token);
    let extent = ImageExtent::new(16, 16);
    let cookie_image = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            2,
            1,
            ImageContentHash::for_streamable(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                ImageFlags::empty(),
                2,
                *blake3::hash(b"staging-clear-cookie").as_bytes(),
                b"staging-clear-cookie",
            ),
            vec![255; 8 * 8 * 4],
            Arc::new(TrackedMipProvider {
                _token: cookie_token,
            }),
        )
        .unwrap(),
    );

    let mut staging = ViewData::default();
    let mut scratch = ViewCaptureScratch::default();
    let (gi_weak, arena_weak) = {
        let mut world = World::new();
        let mut images = Assets::<ImageAsset>::default();
        let cookie_handle = allocate_anonymous_handle().unwrap();
        images.insert(cookie_handle, cookie_image);
        world.insert_resource(images);

        let camera = world
            .spawn(crate::Gi2dSettings {
                enabled: true,
                ..Default::default()
            })
            .id();
        world.spawn((
            crate::sprite::Sprite::default(),
            crate::lighting::Emissive2d {
                gi_strength: 2.0,
                ..Default::default()
            },
            Transform::default(),
        ));
        world.spawn((
            crate::lighting::PointLight2d::default().with_radius(20.0),
            crate::lighting::LocalLightOptics2d {
                cookie: Some(nara_asset::AssetSlot::Handle(cookie_handle)),
                ..Default::default()
            },
            Transform::from_xy(-2.0, 0.0),
        ));
        let pentagon = crate::lighting::LightOccluderShape2d::polygon(
            (0..5)
                .map(|i| Vec2::from_angle(std::f32::consts::TAU * i as f32 / 5.0))
                .collect(),
        )
        .unwrap();
        world.spawn((
            crate::lighting::LightOccluder2d::default(),
            pentagon,
            Transform::from_xy(0.5, 0.0),
        ));
        register_spatial(&mut world);
        let mut schedule = Schedule::default();
        schedule.add_systems(propagate_spatial);
        schedule.run(&mut world);

        let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_core::RenderLayerMask::DEFAULT,
            RenderTarget::PrimaryWindow,
            viewport,
            ViewMapping2d::orthographic(Mat3::IDENTITY, 10.0, viewport).unwrap(),
            0,
            None,
        );
        let mut snapshot = crate::lighting::capture_view_lighting_2d(&world, &view).unwrap();
        snapshot.set_gi_outcome(crate::lighting::Gi2dViewDiagnostics {
            status: crate::Gi2dViewStatus {
                solver: crate::Gi2dSolver::RadianceCascades,
                fallback: None,
            },
            cascade_count: 1,
            probe_extent: [8, 8],
        });
        let grid = ShadowGrid::for_view(&view, &snapshot).unwrap();
        ViewData::capture_into(
            &mut staging,
            &mut scratch,
            &view,
            &snapshot,
            Some(grid),
            LightingTier::Tiled,
            8192,
        )
        .unwrap();

        let gi_weak = Arc::downgrade(&staging.gi.as_ref().expect("captured GI emitters").1);
        let arena_weak = Arc::downgrade(
            staging
                .casters
                .iter()
                .find_map(ExtractedLightOccluder2d::arena_arc)
                .expect("captured polygon arena caster"),
        );
        (gi_weak, arena_weak)
    };

    // World and LightingSnapshot2d are dropped; staging is now the sole owner of all three payloads.
    assert_eq!(gi_weak.strong_count(), 1);
    assert_eq!(arena_weak.strong_count(), 1);
    assert_eq!(cookie_weak.strong_count(), 1);

    let lights_cap = staging.lights.capacity();
    let casters_cap = staging.casters.capacity();
    let contour_caps = staging.contours.capacities();
    let cookie_caps = staging.cookies.capacities();
    let lights_ptr = staging.lights.as_ptr();
    let casters_ptr = staging.casters.as_ptr();
    let cookie_tiles_ptr = staging.cookies.tiles_ptr();
    assert!(casters_cap > 0);
    assert!(cookie_caps.0 > 0 && cookie_caps.1 > 0);

    staging.clear_retained_handles();

    assert_eq!(gi_weak.strong_count(), 0);
    assert_eq!(arena_weak.strong_count(), 0);
    assert_eq!(cookie_weak.strong_count(), 0);
    assert!(staging.gi.is_none());
    assert!(staging.casters.is_empty());
    assert_eq!(
        staging.cookies.budget(),
        crate::lighting::LightingBudgetCount2d::default()
    );
    assert_eq!(staging.lights.capacity(), lights_cap);
    assert_eq!(staging.casters.capacity(), casters_cap);
    assert_eq!(staging.contours.capacities(), contour_caps);
    assert_eq!(staging.cookies.capacities(), cookie_caps);
    assert_eq!(staging.lights.as_ptr(), lights_ptr);
    assert_eq!(staging.casters.as_ptr(), casters_ptr);
    assert_eq!(staging.cookies.tiles_ptr(), cookie_tiles_ptr);
}
