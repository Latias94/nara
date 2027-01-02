use super::*;

/// Exact IEEE-754 binary16 round-to-nearest-even quantization for positive normal/subnormal values.
fn round_f16(value: f32) -> f32 {
    if value <= 0.0 || !value.is_finite() {
        return 0.0;
    }
    let bits = value.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32 - 127;
    let mant = bits & 0x7fffff;
    if exp < -24 {
        return 0.0;
    }
    if exp < -14 {
        let shift = (-14 - exp) + 13;
        let sig = 0x800000u32 | mant;
        let half = 1u32 << (shift - 1);
        let rem = sig & ((1u32 << shift) - 1);
        let mut q = sig >> shift;
        if rem > half || (rem == half && (q & 1) != 0) {
            q += 1;
        }
        return (q as f32) * 2.0_f32.powi(-24);
    }
    let half = 1u32 << 12;
    let rem = mant & ((1u32 << 13) - 1);
    let mut q_mant = mant >> 13;
    if rem > half || (rem == half && (q_mant & 1) != 0) {
        q_mant += 1;
    }
    let mut q_exp = exp;
    if q_mant >= 1024 {
        q_mant = 0;
        q_exp += 1;
    }
    (1.0 + q_mant as f32 / 1024.0) * 2.0_f32.powi(q_exp)
}

#[test]
fn committed_lifetime_tracks_applied_half_float_decay_until_the_shader_cutoff() {
    let mut seconds = remaining_history(0., 1., 1., true, true);
    assert_eq!(remaining_history(seconds, 1., 1., false, false), seconds);
    assert_eq!(remaining_history(seconds, 1., 1., true, false), 0.);
    let mut crush = 1.;
    let decay = 1. - MIN_TRAIL_DECAY_DROP as f32;
    for _ in 0..3000 {
        crush *= decay;
        if crush < 1.0e-4 {
            crush = 0.;
        }
        crush = round_f16(crush);
        seconds = remaining_history(seconds, 1., decay, false, false);
        assert!(seconds > 0. || crush == 0.);
    }
    assert_eq!(seconds, 0.);
}

#[test]
fn trail_decay_reaches_five_percent_at_recovery_seconds() {
    for recovery in [0.5, 2.0, 4.5, 12.0] {
        let residual = trail_decay_factor(recovery, recovery);
        assert!(
            (residual - 0.05).abs() < 1.0e-5,
            "recovery={recovery}: expected 0.05, got {residual}"
        );
        assert_eq!(trail_decay_factor(0.0, recovery), 1.0);
    }
}

#[test]
fn long_recovery_3600s_at_60fps_converges_without_f16_stagnation() {
    let recovery = 3600.0_f64;
    let dt = 1.0 / 60.0;
    let steps = (recovery / dt).round() as usize;

    // Confirm naive per-frame f16 decay stagnates at 1.0.
    let naive_factor = trail_decay_factor(dt, recovery);
    let mut naive_val = 1.0_f32;
    for _ in 0..1000 {
        naive_val = round_f16(naive_val * naive_factor);
    }
    assert_eq!(
        naive_val, 1.0,
        "naive f16 decay should demonstrate stagnation at 3600s/60fps"
    );

    // Accumulated decay must converge cleanly near 5% residual over 3600s at 60fps.
    let mut val = 1.0_f32;
    let mut pending_dt = 0.0_f64;
    let mut applied_steps = 0usize;
    for _ in 0..steps {
        let (factor, next_pending) = resolve_trail_decay(pending_dt, dt, recovery);
        pending_dt = next_pending;
        if factor < 1.0 {
            val = round_f16(val * factor);
            applied_steps += 1;
        }
    }
    assert!(
        applied_steps > 500 && applied_steps < 1000,
        "expected ~760 batched steps, got {applied_steps}"
    );
    assert!(
        (val - 0.05).abs() < 0.005,
        "3600s at 60fps must converge to ~0.05 in Rgba16Float, got {val}"
    );

    // Pause (dt=0) preserves pending time; reset clears it.
    let (_, paused_pending) = resolve_trail_decay(1.25, 0.0, recovery);
    assert_eq!(paused_pending, 1.25);
}

#[test]
fn vertical_filter_rejects_bridges_and_underground_tunnels() {
    // Grass spans [0.0, 0.85]; bridge vehicle bottom is at y = 3.0 with 0.4 m falloff.
    assert_eq!(vertical_contact_weight(3.0, 4.5, 0.0, 0.85, 0.4), 0.0);
    // Underground capsule top is at y = -1.0 with 0.4 m falloff.
    assert_eq!(vertical_contact_weight(-2.5, -1.0, 0.0, 0.85, 0.4), 0.0);
    // Standing character feet at y = 0.0 -> full contact.
    assert_eq!(vertical_contact_weight(0.0, 1.8, 0.0, 0.85, 0.4), 1.0);
    // Hovering slightly within falloff -> smooth attenuation in (0, 1).
    let mid = vertical_contact_weight(1.05, 2.0, 0.0, 0.85, 0.4);
    assert!(mid > 0.4 && mid < 0.6, "expected ~0.5, got {mid}");
}

#[test]
fn scaled_and_non_uniformly_scaled_field_accepts_world_edge_contacts() {
    use crate::{FoliageField3d, FoliageSettings3d};
    use nara_core::{Affine3A, Quat};

    // Heightfield local extent is 10x10 (half_size = 5x5).
    let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(10.0), 0.0).unwrap());
    let settings = FoliageSettings3d {
        blade_height_min: 0.5,
        blade_height_max: 0.8,
        ..Default::default()
    };

    // Non-uniform scale (0.25, 1.0, 2.0): world footprint is X in [-1.25, 1.25], Z in [-10, 10].
    // A sphere of radius=0.8, falloff=0.2 (world reach=1.0) at world x=2.0 overlaps the edge
    // (distance 0.75m < 1.0m), even though local_center.x = 8.0 > half_size.x + 1.0 = 6.0!
    let scaled_xf = Affine3A::from_scale(Vec3::new(0.25, 1.0, 2.0));
    let field = ExtractedField {
        surface: crate::gpu::Surface::new(
            Entity::PLACEHOLDER,
            FoliageField3d::new(Arc::clone(&hf)).with_settings(settings),
            scaled_xf,
        )
        .unwrap(),
        layers: RenderLayers::DEFAULT,
        accumulation_overrides: Default::default(),
        terrain: None,
    };
    let edge_contact = field_vertical_contact(
        field.standalone(),
        Vec3::new(2.0, 0.2, 0.0),
        Vec3::Y,
        0.0,
        0.8,
        0.2,
    );
    assert!(
        edge_contact.is_some_and(|(w, y)| w > 0.99 && y.abs() < 1.0e-5),
        "non-uniformly scaled field (scale_x=0.25) must accept edge contact at x=2.0: {edge_contact:?}"
    );
    // Far outside along X (world x=3.0 -> 1.75m past world edge 1.25m > reach 1.0m) -> rejected.
    assert!(
        field_vertical_contact(
            field.standalone(),
            Vec3::new(3.0, 0.2, 0.0),
            Vec3::Y,
            0.0,
            0.8,
            0.2,
        )
        .is_none()
    );
    // Rotated + non-uniformly scaled (45 deg yaw, scale 0.2 x 1.0 x 1.5).
    let rot_scaled_xf = Affine3A::from_scale_rotation_translation(
        Vec3::new(0.2, 1.0, 1.5),
        Quat::from_rotation_y(std::f32::consts::FRAC_PI_4),
        Vec3::ZERO,
    );
    let rot_field = ExtractedField {
        surface: crate::gpu::Surface::new(
            Entity::PLACEHOLDER,
            FoliageField3d::new(hf).with_settings(settings),
            rot_scaled_xf,
        )
        .unwrap(),
        layers: RenderLayers::DEFAULT,
        accumulation_overrides: Default::default(),
        terrain: None,
    };
    // Along rotated local X axis (world extent = 5 * 0.2 = 1.0m): probe at 1.6m with reach 1.0m.
    let dir_x = rot_scaled_xf.transform_vector3(Vec3::X).normalize();
    let rot_contact = field_vertical_contact(
        rot_field.standalone(),
        dir_x * 1.6 + Vec3::Y * 0.2,
        Vec3::Y,
        0.0,
        0.8,
        0.2,
    );
    assert!(
        rot_contact.is_some_and(|(w, _)| w > 0.99),
        "rotated non-uniformly scaled field must accept edge contact: {rot_contact:?}"
    );
}

#[test]
fn plan_ring_step_unifies_ref_y_on_teleport_and_rewind_and_blocks_paused_stamps() {
    let prev = TrailRingSnapshot {
        initialized: true,
        committed_cell: [0, 0],
        committed_extent: 32.0,
        committed_elapsed: Some(Duration::from_millis(500)),
        committed_ref_y: 10.0,
        committed_pending_decay_dt: 1.5,
    };

    // P2-15 (a): Large horizontal teleport (>= TRAIL_RESOLUTION cells) + modest 5m vertical shift
    // (< 4096m reanchor threshold) MUST reset and re-anchor next_ref_y to the new eye height ONCE.
    let teleport = plan_ring_step(
        Some(prev),
        [i64::from(TRAIL_RESOLUTION) + 4, 0],
        32.0,
        4.5,
        VirtualTime {
            elapsed: Duration::from_millis(600),
            delta: Duration::from_millis(100),
            ..Default::default()
        },
        15.0,
    );
    assert!(teleport.effective_reset);
    assert_eq!(teleport.shift, [0, 0]);
    assert_eq!(teleport.next_ref_y, 15.0);
    assert_eq!(teleport.next_pending_decay_dt, 0.0);
    assert!(teleport.stamp_live);
    let extreme = plan_ring_step(
        Some(TrailRingSnapshot {
            committed_cell: [i64::MAX - 256, 0],
            ..prev
        }),
        [i64::MIN + 256, 0],
        32.,
        4.5,
        VirtualTime {
            elapsed: Duration::from_secs(1),
            ..Default::default()
        },
        0.,
    );
    assert!(extreme.effective_reset);

    // P2-15 (b): Time rewind + 5m vertical shift MUST also reset and re-anchor next_ref_y.
    let rewind = plan_ring_step(
        Some(prev),
        [1, 0],
        32.0,
        4.5,
        VirtualTime {
            elapsed: Duration::from_millis(200),
            delta: Duration::from_millis(16),
            ..Default::default()
        },
        15.0,
    );
    assert!(rewind.effective_reset);
    assert_eq!(rewind.next_ref_y, 15.0);
    assert_eq!(rewind.next_pending_decay_dt, 0.0);
    assert!(rewind.stamp_live);

    // P2-16 (a): Cold init while paused (delta == 0) MUST reset ring cleanly without stamping live contacts!
    let paused_cold = plan_ring_step(
        None,
        [0, 0],
        32.0,
        4.5,
        VirtualTime {
            elapsed: Duration::from_millis(100),
            delta: Duration::ZERO,
            ..Default::default()
        },
        10.0,
    );
    assert!(paused_cold.effective_reset);
    assert!(!paused_cold.stamp_live);

    // P2-16 (b): Extent change while paused (delta == 0) MUST reset ring without stamping live contacts!
    let paused_resize = plan_ring_step(
        Some(prev),
        [0, 0],
        64.0,
        4.5,
        VirtualTime {
            elapsed: Duration::from_millis(500),
            delta: Duration::ZERO,
            ..Default::default()
        },
        10.0,
    );
    assert!(paused_resize.effective_reset);
    assert!(!paused_resize.stamp_live);
    assert_eq!(paused_resize.next_pending_decay_dt, 0.0);
}

struct SplitViewFixture {
    world: World,
    frame: RenderFramePacket,
    fields: Vec<ExtractedField>,
    views: HashMap<RenderViewId, ViewVisibility>,
    reflections: HashSet<RenderViewId>,
}

fn split_view_fixture() -> SplitViewFixture {
    use nara_core::Mat4;
    use nara_ecs::Mut;
    use nara_render_core::ViewMapping3d;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

    use crate::{
        FoliageField3d, FoliageSettings3d, InteractorShape3d, PlanarReflectionGuard,
        WorldInteractor3d, WorldInteractorState3d,
    };

    let mut world = World::new();
    world.insert_resource(VirtualTime {
        elapsed: Duration::from_millis(100),
        delta: Duration::from_millis(100),
        ..Default::default()
    });
    world.init_resource::<WorldInteractorState3d>();
    let primary_cam = world.spawn(RenderLayers::DEFAULT).id();
    let split_cam = world.spawn(RenderLayers::DEFAULT).id();
    let refl_cam = world
        .spawn((PlanarReflectionGuard, RenderLayers::DEFAULT))
        .id();

    let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(30.0), 0.0).unwrap());
    let field = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
        trail_enabled: true,
        trail_extent_m: 32.0,
        ..Default::default()
    });
    let field_entity = world
        .spawn((
            field.clone(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    // Spawn 128 ground-level interactors (exceeding MAX_WORLD_INTERACTORS=64) plus 1 bridge interactor at y=5.0.
    for i in 0..128 {
        let x = (i % 16) as f32 * 0.6 - 4.5;
        let z = (i / 16) as f32 * 0.6 - 2.4;
        world.spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 0.35 },
                radius_falloff: 0.2,
                bend_strength: 1.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(x, 0.2, z)),
            RenderLayers::DEFAULT,
        ));
    }
    world.spawn((
        WorldInteractor3d {
            shape: InteractorShape3d::Sphere { radius: 0.5 },
            radius_falloff: 0.3,
            bend_strength: 1.0,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_xyz(0.0, 5.0, 0.0)),
        RenderLayers::DEFAULT,
    ));
    world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
        let mut query = world.query::<(
            Entity,
            &WorldInteractor3d,
            &GlobalTransform,
            Option<&RenderLayers>,
        )>();
        state.extract_layered(0.1, Default::default(), query.iter(world));
    });

    let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
    let frame = crate::gpu::test_frame(
        &world,
        [
            (primary_cam, mapping),
            (split_cam, mapping),
            (refl_cam, mapping),
        ],
    );
    let views_vec = frame.views();
    world
        .entity_mut(refl_cam)
        .insert(nara_render_3d::PbrViewInheritance {
            consumer: views_vec[0].id,
            camera: primary_cam,
            override_fog: false,
        });

    let mut views = HashMap::new();
    let mut reflections = HashSet::new();
    for view in views_vec {
        if world
            .get::<PlanarReflectionGuard>(view.camera_entity)
            .is_some()
        {
            reflections.insert(view.id);
        }
        views.insert(view.id, ViewVisibility::capture(&world, view));
    }
    let surface =
        crate::gpu::Surface::new(field_entity, field, nara_core::Affine3A::IDENTITY).unwrap();
    let fields = vec![ExtractedField {
        surface,
        layers: RenderLayers::DEFAULT,
        accumulation_overrides: Default::default(),
        terrain: None,
    }];

    SplitViewFixture {
        world,
        frame,
        fields,
        views,
        reflections,
    }
}

#[test]
fn unconfigured_trails_use_the_target_budget() {
    let SplitViewFixture {
        mut world,
        frame,
        fields,
        views,
        reflections,
    } = split_view_fixture();
    assert_eq!(
        RenderMemoryBudget::effective(&world),
        RenderMemoryBudget::for_target()
    );
    let mut shared = FoliageTrailShared::default();
    shared.extract_submission(
        &world,
        &[&frame],
        &fields,
        &views,
        &reflections,
        Some(frame.presentation_stamp()),
    );
    assert_eq!(
        shared.budget_limit,
        RenderMemoryBudget::for_target().resolved_foliage_trail_budget_bytes()
    );
    use nara_core::MemoryPressureLevel::*;
    let mut budget = RenderMemoryBudget::desktop();
    for (pressure, cap, expected) in [
        (Elevated, 100, 50),
        (Critical, 80, 20),
        (Nominal, 80, 80),
        (Critical, 0, 0),
    ] {
        budget.foliage_trail_budget_bytes = Some(cap);
        world.insert_resource(budget);
        world.insert_resource(nara_render_core::gpu::RenderMemoryPressure(pressure));
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &reflections,
            Some(frame.presentation_stamp()),
        );
        assert_eq!(shared.budget_limit, expected);
    }
}

#[test]
fn split_views_share_one_budget_and_skip_distant_patches() {
    let SplitViewFixture {
        mut world,
        frame,
        mut fields,
        views,
        reflections,
    } = split_view_fixture();
    world.insert_resource(RenderMemoryBudget::for_preset(Desktop));
    for i in 0..70 {
        let entity = world.spawn_empty().id();
        let component = fields[0].surface.component.clone();
        let x = if i == 0 { 1000. } else { 0. };
        fields.push(ExtractedField {
            surface: crate::gpu::Surface::new(
                entity,
                component,
                nara_core::Affine3A::from_translation(Vec3::X * x),
            )
            .unwrap(),
            layers: RenderLayers::DEFAULT,
            accumulation_overrides: Default::default(),
            terrain: None,
        });
    }
    let mut shared = FoliageTrailShared::default();
    shared.extract_submission(
        &world,
        &[&frame],
        &fields,
        &views,
        &reflections,
        Some(frame.presentation_stamp()),
    );
    let limit = RenderMemoryBudget::DEFAULT_DESKTOP_FOLIAGE_TRAIL_BUDGET_BYTES;
    assert_eq!(shared.ring_keys.len() as u64 * RING_BYTES, limit);
    assert!(
        !shared
            .plans
            .keys()
            .any(|k| k.field == fields[1].surface.entity)
    );
    assert_eq!(shared.interactor_stats.submitted, 70 * 2 * 128);
    assert_eq!(shared.interactor_stats.applied, 64 * 128);
    assert_eq!(shared.interactor_stats.dropped(), 76 * 128);
    let first_view = shared.ring_keys[0].view;
    shared.committed_submissions = 2;
    shared.extract_submission(
        &world,
        &[&frame],
        &fields,
        &views,
        &reflections,
        Some(frame.presentation_stamp()),
    );
    assert!(shared.ring_keys.iter().all(|key| key.view != first_view));
    let [old, recent, retired] = std::array::from_fn(|i| shared.ring_keys[i]);
    let idle = [(recent, 12), (retired, 5), (old, 7)];
    let mut pending = HashSet::from([retired]);
    retire_idle_rings(
        limit,
        limit - 2 * RING_BYTES,
        idle.into_iter(),
        &mut pending,
    );
    assert_eq!(pending, HashSet::from([retired]));
    retire_idle_rings(limit, limit - RING_BYTES, idle.into_iter(), &mut pending);
    assert_eq!(pending, HashSet::from([retired, old]));
    retire_idle_rings(0, RING_BYTES, idle.into_iter(), &mut pending);
    assert_eq!(pending, HashSet::from([retired, old, recent]));

    use nara_render_core::gpu::RenderBudgetPreset::*;
    for (preset, bytes, rings) in [
        (Desktop, None, 64),
        (BalancedUma, None, 32),
        (CompactTbdr, None, 8),
        (Desktop, Some(2 * RING_BYTES - 1), 1),
        (Desktop, Some(RING_BYTES - 1), 0),
        (Desktop, Some(0), 0),
        (CompactTbdr, Some(9 * RING_BYTES), 9),
    ] {
        let mut budget = RenderMemoryBudget::for_preset(preset);
        if bytes.is_some() {
            budget.foliage_trail_budget_bytes = bytes;
        }
        world.insert_resource(budget);
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &reflections,
            Some(frame.presentation_stamp()),
        );
        assert_eq!(shared.ring_keys.len(), rings);
        assert_eq!(shared.interactor_stats.applied, rings * 128);
    }
}
#[test]
fn steady_extraction_reuses_scratch_and_disjoint_plan_ranges() {
    let SplitViewFixture {
        world,
        frame,
        fields,
        views,
        reflections,
    } = split_view_fixture();
    let mut shared = FoliageTrailShared::default();
    let mut storage = None;
    for _ in 0..125 {
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &reflections,
            Some(frame.presentation_stamp()),
        );
        assert_eq!(shared.ring_keys.len(), 2);
        assert_eq!(shared.interactors.len(), 256);
        for (i, key) in shared.ring_keys.iter().enumerate() {
            assert_eq!(shared.plans[key].interactors, i * 128..(i + 1) * 128);
        }
        let current = (
            shared.active_samples.capacity(),
            shared.ordered_views.capacity(),
            shared.trail_fields.capacity(),
            shared.ranked_interactors.capacity(),
            shared.interactors.capacity(),
            shared.interactors.as_ptr(),
            shared.ring_keys.capacity(),
            shared.ring_keys.as_ptr(),
            shared.plans.capacity(),
            shared.view_sources.capacity(),
        );
        if let Some(previous) = storage {
            assert_eq!(current, previous);
        }
        storage = Some(current);
    }
    shared.extract_submission(&world, &[&frame], &[], &views, &reflections, None);
    assert!(
        shared.ring_keys.is_empty() && shared.interactors.is_empty() && shared.plans.is_empty()
    );
}

#[test]
fn trail_extraction_accepts_over_64_interactors_rejects_bridges_and_isolates_views() {
    let SplitViewFixture {
        world,
        frame,
        fields,
        views,
        reflections,
    } = split_view_fixture();
    let views_vec = frame.views();
    let field_entity = fields[0].surface.entity;
    let mut shared = FoliageTrailShared::default();
    shared.extract_submission(
        &world,
        &[&frame],
        &fields,
        &views,
        &reflections,
        Some(frame.presentation_stamp()),
    );

    shared.clear_caches();
    let primary_key = TrailRingKey {
        terrain: None,
        field_exempt: false,
        view: views_vec[0].id,
        field: field_entity,
        origin_exempt: false,
    };
    let split_key = TrailRingKey {
        terrain: None,
        field_exempt: false,
        view: views_vec[1].id,
        field: field_entity,
        origin_exempt: false,
    };
    assert_eq!(shared.debug_plan_interactor_count(&primary_key), Some(128));
    assert_eq!(shared.debug_plan_interactor_count(&split_key), Some(128));
    assert_eq!(
        shared.debug_view_source(views_vec[0].id),
        Some(TrailViewSource {
            view: views_vec[0].id,
            origin_exempt: false,
        })
    );
    assert_eq!(
        shared.debug_view_source(views_vec[1].id),
        Some(TrailViewSource {
            view: views_vec[1].id,
            origin_exempt: false,
        })
    );
    // Reflection view inherits its exact `consumer` primary view without creating its own plan.
    assert_eq!(
        shared.debug_view_source(views_vec[2].id),
        Some(TrailViewSource {
            view: views_vec[0].id,
            origin_exempt: false,
        })
    );
    assert!(
        shared
            .debug_plan_interactor_count(&TrailRingKey {
                terrain: None,
                field_exempt: false,
                view: views_vec[2].id,
                field: field_entity,
                origin_exempt: false,
            })
            .is_none()
    );
}

#[test]
fn subviews_sharing_camera_and_same_layer_reflection_stay_isolated() {
    use nara_core::Color;
    use nara_ecs::Mut;
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
    };
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

    use crate::{
        FoliageField3d, FoliageSettings3d, InteractorShape3d, PlanarReflectionGuard,
        WorldInteractor3d, WorldInteractorState3d,
    };

    let mut world = World::new();
    world.insert_resource(VirtualTime {
        elapsed: Duration::from_millis(100),
        delta: Duration::from_millis(100),
        ..Default::default()
    });
    world.init_resource::<WorldInteractorState3d>();
    let shared_cam = world.spawn(RenderLayers::DEFAULT).id();
    let other_cam = world.spawn(RenderLayers::DEFAULT).id();
    let orphan_refl_cam = world
        .spawn((PlanarReflectionGuard, RenderLayers::DEFAULT))
        .id();
    let valid_refl_cam = world
        .spawn((PlanarReflectionGuard, RenderLayers::DEFAULT))
        .id();

    let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(64.0), 0.0).unwrap());
    let field = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
        trail_enabled: true,
        trail_extent_m: 16.0,
        ..Default::default()
    });
    let field_entity = world
        .spawn((
            field.clone(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    // Interactor near x = 0 (visible to subview 0 at x=0, outside subview 1 at x=30).
    world.spawn((
        WorldInteractor3d {
            shape: InteractorShape3d::Sphere { radius: 0.5 },
            radius_falloff: 0.2,
            bend_strength: 1.0,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.2, 0.0)),
        RenderLayers::DEFAULT,
    ));
    world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
        let mut query = world.query::<(
            Entity,
            &WorldInteractor3d,
            &GlobalTransform,
            Option<&RenderLayers>,
        )>();
        state.extract_layered(0.1, Default::default(), query.iter(world));
    });

    let root_id = RenderViewId::try_acquire().unwrap();
    let subview_a = root_id.subview(0);
    let subview_b = root_id.subview(1);
    let other_view_id = RenderViewId::try_acquire().unwrap();
    let missing_consumer_id = RenderViewId::try_acquire().unwrap();
    let orphan_refl_id = RenderViewId::try_acquire().unwrap();
    let valid_refl_id = RenderViewId::try_acquire().unwrap();

    world
        .entity_mut(orphan_refl_cam)
        .insert(nara_render_3d::PbrViewInheritance {
            consumer: missing_consumer_id,
            camera: other_cam,
            override_fog: false,
        });
    world
        .entity_mut(valid_refl_cam)
        .insert(nara_render_3d::PbrViewInheritance {
            consumer: subview_b,
            camera: shared_cam,
            override_fog: false,
        });

    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let make_mapping = |eye: Vec3| {
        let proj = nara_render_3d::CameraProjection::Perspective {
            fov_y: 60.0_f32.to_radians(),
            near: 0.1,
            far: Some(100.0),
        };
        let pose = Transform::from_translation(eye)
            .try_looking_at(eye + Vec3::NEG_Z, Vec3::Y)
            .unwrap();
        proj.view_mapping(pose.affine().into(), viewport).unwrap()
    };
    let mut extracted_views = ExtractedViews::default();
    for (order, (id, camera_entity, eye)) in [
        (subview_a, shared_cam, Vec3::new(0.0, 3.0, 0.0)),
        (subview_b, shared_cam, Vec3::new(30.0, 8.0, 0.0)),
        (other_view_id, other_cam, Vec3::new(0.0, 3.0, 0.0)),
        (orphan_refl_id, orphan_refl_cam, Vec3::new(0.0, 3.0, 0.0)),
        (valid_refl_id, valid_refl_cam, Vec3::new(30.0, 8.0, 0.0)),
    ]
    .into_iter()
    .enumerate()
    {
        extracted_views.push(ExtractedView {
            view_layers: RenderLayers::DEFAULT.mask(),
            id,
            camera_entity,
            viewport,
            mapping: make_mapping(eye).into(),
            target: RenderTarget::Image(image.image()),
            order: order as i32,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
    }
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &extracted_views,
        image,
    )
    .unwrap()
    .unwrap();

    let mut views = HashMap::new();
    let mut reflections = HashSet::new();
    for view in frame.views() {
        if world
            .get::<PlanarReflectionGuard>(view.camera_entity)
            .is_some()
        {
            reflections.insert(view.id);
        }
        views.insert(view.id, ViewVisibility::capture(&world, view));
    }
    let surface =
        crate::gpu::Surface::new(field_entity, field, nara_core::Affine3A::IDENTITY).unwrap();
    let fields = vec![ExtractedField {
        surface,
        layers: RenderLayers::DEFAULT,
        accumulation_overrides: Default::default(),
        terrain: None,
    }];

    let mut shared = FoliageTrailShared::default();
    shared.extract_submission(
        &world,
        &[&frame],
        &fields,
        &views,
        &reflections,
        Some(frame.presentation_stamp()),
    );

    let key_a = TrailRingKey {
        terrain: None,
        field_exempt: false,
        view: subview_a,
        field: field_entity,
        origin_exempt: false,
    };
    let key_b = TrailRingKey {
        terrain: None,
        field_exempt: false,
        view: subview_b,
        field: field_entity,
        origin_exempt: false,
    };
    // Both sub-views share `shared_cam` yet get independent plans with distinct eye positions.
    assert_eq!(shared.debug_plan_interactor_count(&key_a), Some(1));
    assert_eq!(shared.debug_plan_interactor_count(&key_b), Some(0));
    assert!(!shared.ring_keys.contains(&key_b));
    assert_eq!(shared.debug_plan_ref_y(&key_a), Some(3.0));
    assert_eq!(shared.debug_plan_ref_y(&key_b), Some(8.0));

    // Reflection targeting `subview_b` inherits `subview_b` specifically (not `subview_a` or `other_view_id`).
    assert_eq!(
        shared.debug_view_source(valid_refl_id),
        Some(TrailViewSource {
            view: subview_b,
            origin_exempt: false,
        })
    );
    // Reflection whose `consumer` is absent MUST NOT fall back to any layer-overlapping primary view!
    assert_eq!(shared.debug_view_source(orphan_refl_id), None);
}

#[test]
fn multiple_fields_in_one_view_keep_distinct_recovery_extent_and_layers() {
    use nara_core::Mat4;
    use nara_ecs::Mut;
    use nara_render_core::ViewMapping3d;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

    use crate::{
        FoliageField3d, FoliageSettings3d, InteractorShape3d, WorldInteractor3d,
        WorldInteractorState3d,
    };

    let mut world = World::new();
    world.insert_resource(VirtualTime {
        elapsed: Duration::from_millis(100),
        delta: Duration::from_millis(100),
        ..Default::default()
    });
    world.init_resource::<WorldInteractorState3d>();
    let all_layers = RenderLayers::layer(0).with(1);
    let cam = world.spawn(all_layers).id();

    let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(30.0), 0.0).unwrap());
    let field_a = FoliageField3d::new(Arc::clone(&hf)).with_settings(FoliageSettings3d {
        trail_enabled: true,
        trail_extent_m: 16.0,
        trail_recovery_seconds: 0.5,
        ..Default::default()
    });
    let field_b = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
        trail_enabled: true,
        trail_extent_m: 64.0,
        trail_recovery_seconds: 12.0,
        ..Default::default()
    });
    let entity_a = world
        .spawn((
            field_a.clone(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            RenderLayers::layer(0),
        ))
        .id();
    let entity_b = world
        .spawn((
            field_b.clone(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            RenderLayers::layer(1),
        ))
        .id();

    // Spawn 1 interactor on layer 0 and 2 interactors on layer 1 at the exact same elevation.
    world.spawn((
        WorldInteractor3d {
            shape: InteractorShape3d::Sphere { radius: 0.4 },
            radius_falloff: 0.2,
            bend_strength: 1.0,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.2, 0.0)),
        RenderLayers::layer(0),
    ));
    for x in [-1.5, 1.5] {
        world.spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 0.4 },
                radius_falloff: 0.2,
                bend_strength: 1.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(x, 0.2, 0.0)),
            RenderLayers::layer(1),
        ));
    }
    world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
        let mut query = world.query::<(
            Entity,
            &WorldInteractor3d,
            &GlobalTransform,
            Option<&RenderLayers>,
        )>();
        state.extract_layered(0.1, Default::default(), query.iter(world));
    });

    let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
    let frame = crate::gpu::test_frame(&world, [(cam, mapping)]);
    let view_id = frame.views()[0].id;
    let mut views = HashMap::new();
    views.insert(view_id, ViewVisibility::capture(&world, &frame.views()[0]));
    let fields = vec![
        ExtractedField {
            surface: crate::gpu::Surface::new(entity_a, field_a, nara_core::Affine3A::IDENTITY)
                .unwrap(),
            layers: RenderLayers::layer(0),
            accumulation_overrides: Default::default(),
            terrain: None,
        },
        ExtractedField {
            surface: crate::gpu::Surface::new(entity_b, field_b, nara_core::Affine3A::IDENTITY)
                .unwrap(),
            layers: RenderLayers::layer(1),
            accumulation_overrides: Default::default(),
            terrain: None,
        },
    ];

    let mut shared = FoliageTrailShared::default();
    shared.extract_submission(
        &world,
        &[&frame],
        &fields,
        &views,
        &HashSet::new(),
        Some(frame.presentation_stamp()),
    );

    let key_a = TrailRingKey {
        terrain: None,
        field_exempt: false,
        view: view_id,
        field: entity_a,
        origin_exempt: false,
    };
    let key_b = TrailRingKey {
        terrain: None,
        field_exempt: false,
        view: view_id,
        field: entity_b,
        origin_exempt: false,
    };
    assert_eq!(shared.debug_plan_extent(&key_a), Some(16.0));
    assert_eq!(shared.debug_plan_extent(&key_b), Some(64.0));
    assert_eq!(shared.debug_plan_interactor_count(&key_a), Some(1));
    assert_eq!(shared.debug_plan_interactor_count(&key_b), Some(2));
    // Distinct decay steps when advancing a committed ring: 0.5s vs 12.0s.
    let step_a = plan_ring_step(
        Some(TrailRingSnapshot {
            initialized: true,
            committed_cell: [0, 0],
            committed_extent: 16.0,
            committed_elapsed: Some(Duration::from_millis(100)),
            committed_ref_y: 0.0,
            committed_pending_decay_dt: 0.0,
        }),
        [0, 0],
        16.0,
        0.5,
        VirtualTime {
            elapsed: Duration::from_millis(600),
            delta: Duration::from_millis(500),
            ..Default::default()
        },
        0.0,
    );
    let step_b = plan_ring_step(
        Some(TrailRingSnapshot {
            initialized: true,
            committed_cell: [0, 0],
            committed_extent: 64.0,
            committed_elapsed: Some(Duration::from_millis(100)),
            committed_ref_y: 0.0,
            committed_pending_decay_dt: 0.0,
        }),
        [0, 0],
        64.0,
        12.0,
        VirtualTime {
            elapsed: Duration::from_millis(600),
            delta: Duration::from_millis(500),
            ..Default::default()
        },
        0.0,
    );
    assert!((step_a.decay - 0.05).abs() < 1.0e-5);
    assert!(step_b.decay > 0.85);
    assert!(shared.debug_plan_decay(&key_a) == Some(1.0));
}

#[test]
fn restricted_storage_texture_capabilities_skip_compute_pipeline_and_use_fallback() {
    use nara_core::Mat4;
    use nara_render_core::{
        ViewMapping3d,
        gpu::{GpuCapabilitiesSummary, GpuFeatureTier},
    };
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

    use crate::{FoliageField3d, FoliageSettings3d};

    let mut shared = FoliageTrailShared::default();
    let restricted = GpuCapabilitiesSummary {
        tier: GpuFeatureTier::FullCompute,
        compute_shaders: true,
        storage_buffers: true,
        storage_textures: false,
        max_storage_textures_per_shader_stage: 0,
        msaa_4x: false,
        timestamp_queries: false,
        material_submission: Default::default(),
    };
    shared.prepare_device(restricted);
    assert!(!shared.supports_gpu_trail());

    let mut world = World::new();
    world.insert_resource(VirtualTime {
        elapsed: Duration::from_millis(100),
        delta: Duration::from_millis(100),
        ..Default::default()
    });
    let cam = world.spawn(RenderLayers::DEFAULT).id();
    let hf = Arc::new(Heightfield3dAsset::flat(5, 5, Vec2::splat(16.0), 0.0).unwrap());
    let field = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
        trail_enabled: true,
        ..Default::default()
    });
    let field_entity = world
        .spawn((
            field.clone(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let frame =
        crate::gpu::test_frame(&world, [(cam, ViewMapping3d::new(Mat4::IDENTITY).unwrap())]);
    let view_id = frame.views()[0].id;
    let mut views = HashMap::new();
    views.insert(view_id, ViewVisibility::capture(&world, &frame.views()[0]));
    let fields = vec![ExtractedField {
        surface: crate::gpu::Surface::new(field_entity, field, nara_core::Affine3A::IDENTITY)
            .unwrap(),
        layers: RenderLayers::DEFAULT,
        accumulation_overrides: Default::default(),
        terrain: None,
    }];

    shared.extract_submission(
        &world,
        &[&frame],
        &fields,
        &views,
        &HashSet::new(),
        Some(frame.presentation_stamp()),
    );
    let key = TrailRingKey {
        terrain: None,
        field_exempt: false,
        view: view_id,
        field: field_entity,
        origin_exempt: false,
    };
    assert!(shared.debug_plan_interactor_count(&key).is_none());
    assert!(shared.debug_view_source(view_id).is_none());
    assert!(!shared.debug_has_compute_gpu());
    assert!(!shared.debug_has_fallback_texture());
}

#[test]
fn failed_trail_submissions_do_not_age_or_reassign_committed_rings() {
    let mut shared = FoliageTrailShared::default();
    let initial = Entity::from_bits(1);
    let other = Entity::from_bits(2);
    let mut usage = RingUsage::new(initial);
    shared.finish_submission(true);
    usage.finish(Some(shared.committed_submissions));
    for _ in 0..=RING_IDLE_SUBMISSIONS {
        shared.submission += 1;
        usage.staged_camera = other;
        shared.finish_submission(false);
        usage.finish(None);
    }
    assert_eq!(usage.camera, initial);
    assert_eq!(usage.last_used_submission, 1);
    assert_eq!(shared.committed_submissions, 1);
    assert!(usage.retained(shared.committed_submissions + RING_IDLE_SUBMISSIONS));
    assert!(!usage.retained(shared.committed_submissions + RING_IDLE_SUBMISSIONS + 1));
    usage.staged_camera = other;
    usage.finish(Some(2));
    assert_eq!(usage.camera, other);
    assert_eq!(usage.last_used_submission, 2);
}

#[test]
fn mixed_origin_contacts_use_the_field_frame_and_absolute_ground_height() {
    use crate::{FoliageField3d, GpuWorldInteractor3d};
    let offset = Vec3::new(100.0, 40.0, -200.0);
    for field_exempt in [false, true] {
        let translation = if field_exempt { offset } else { Vec3::ZERO };
        let field = ExtractedField {
            surface: crate::gpu::Surface::new(
                Entity::from_bits(1),
                FoliageField3d::new(Arc::new(
                    Heightfield3dAsset::flat(5, 5, Vec2::splat(8.0), 0.0).unwrap(),
                )),
                nara_core::Affine3A::from_translation(translation),
            )
            .unwrap(),
            layers: RenderLayers::DEFAULT,
            accumulation_overrides: Default::default(),
            terrain: None,
        };
        let position = offset - translation + Vec3::Y * 0.25;
        let sample = WorldInteractorSample {
            entity: Entity::from_bits(2),
            render_layers: None,
            row: GpuWorldInteractor3d {
                position_radius: [position.x, position.y, position.z, 0.5],
                axis_half_height: [0.0, 1.0, 0.0, 0.0],
                velocity_strength: [0.0, 0.0, 0.0, 1.0],
                params: [0.25, 0.0, 0.0, 0.0],
            },
        };
        let mut rows = Vec::new();
        let stats = collect_trail_interactors(
            &[(sample, !field_exempt)],
            field.standalone(),
            RenderLayers::DEFAULT,
            [100.0, 40.0, -200.0],
            field_exempt,
            [92.0, -208.0],
            16.0,
            [100.0, 40.0, -200.0],
            38.0,
            &mut Vec::new(),
            &mut rows,
        );
        assert_eq!(stats.applied, 1);
        assert_eq!(rows[0].pos_radius, [8.0, 2.0, 8.0, 0.5]);
    }
}

#[test]
fn trail_interactor_overflow_keeps_nearest_in_order_and_tracks_dropped() {
    use crate::{FoliageField3d, FoliageSettings3d, GpuWorldInteractor3d};

    let hf = Arc::new(Heightfield3dAsset::flat(5, 5, Vec2::splat(64.0), 0.0).unwrap());
    let field = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
        trail_enabled: true,
        trail_extent_m: 64.0,
        ..Default::default()
    });
    let extracted = ExtractedField {
        surface: crate::gpu::Surface::new(
            Entity::from_bits(1),
            field,
            nara_core::Affine3A::IDENTITY,
        )
        .unwrap(),
        layers: RenderLayers::DEFAULT,
        accumulation_overrides: Default::default(),
        terrain: None,
    };
    let total = MAX_TRAIL_INTERACTORS + 9;
    let samples: Vec<(WorldInteractorSample, bool)> = (0..total)
        .map(|i| {
            // Reverse distance order so closest interactors sit at the end of the slice.
            let x = (total - 1 - i) as f32 * 0.08;
            (
                WorldInteractorSample {
                    entity: Entity::from_bits((i + 10) as u64),
                    render_layers: Some(RenderLayers::DEFAULT),
                    row: GpuWorldInteractor3d {
                        position_radius: [x, 0.25, 0.0, 0.5],
                        axis_half_height: [0.0, 1.0, 0.0, 0.0],
                        velocity_strength: [0.0, 0.0, 0.0, 1.0],
                        params: [0.25, 0.0, 0.0, 0.0],
                    },
                },
                false,
            )
        })
        .collect();

    let mut scratch = Vec::new();
    let mut rows = Vec::new();
    let stats = collect_trail_interactors(
        &samples,
        extracted.standalone(),
        RenderLayers::DEFAULT,
        [0.0; 3],
        false,
        [-32.0, -32.0],
        64.0,
        [0.0, 0.0, 0.0],
        0.0,
        &mut scratch,
        &mut rows,
    );
    assert_eq!(rows.len(), MAX_TRAIL_INTERACTORS);
    assert_eq!(stats, WorldBudgetCount3d::new(total, MAX_TRAIL_INTERACTORS));
    assert_eq!(stats.dropped(), 9);
    // Nearest interactors (world x = 0.0, 0.08, ...) map to rel_x = 32.0, 32.08, ...
    assert!((rows[0].pos_radius[0] - 32.0).abs() < 1.0e-4);
    assert!((rows[1].pos_radius[0] - 32.08).abs() < 1.0e-4);
    for pair in rows.windows(2) {
        assert!(pair[0].pos_radius[0] <= pair[1].pos_radius[0]);
    }
}

#[test]
fn trail_uses_captured_origin_for_fields_and_interactors() {
    let SplitViewFixture {
        mut world,
        frame,
        fields,
        views,
        reflections,
    } = split_view_fixture();
    world.insert_resource(nara_scene::WorldOriginOffset3d {
        accumulated_offset: [8192.; 3],
        ..Default::default()
    });
    let mut shared = FoliageTrailShared::default();
    shared.extract_submission(
        &world,
        &[&frame],
        &fields,
        &views,
        &reflections,
        Some(frame.presentation_stamp()),
    );
    assert!(
        shared
            .plans
            .values()
            .any(|plan| plan.interactors.len() == 128)
    );
}

#[test]
fn trail_cell_leaves_room_for_half_the_grid() {
    let half = i64::from(TRAIL_RESOLUTION / 2);
    assert_eq!(
        trail_cell([-f64::MAX, 0., f64::MAX], 0.1),
        Some([i64::MIN + half, i64::MAX - half])
    );
    assert_eq!(trail_cell([0., f64::NAN, 0.], 0.1), None);
    assert_eq!(trail_cell([f64::INFINITY, 0., 1.], 0.1), None);
}
