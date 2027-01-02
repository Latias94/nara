use crate::*;
use beluga_core::{
    Affine2d, AlphaEncoding, AtlasPageData, AttachmentData, BlendMode, BoneData, ClipData,
    ClipMaskData, ClipScope, Curve1D, CurveInterp, EventKey, InheritMode, Keyframe, LoadLimits,
    LocalBonePose, MixBlend, ParamData, RigData, SkinData, SkinEntry, SlotData, SocketPose2d,
    SpringChainData, StateMachineData, StateNodeData, StateTransition, SubRigAnchorData, TrackData,
    TransitionCondition, encode_blg1,
};
use nara_app::{App, FixedEventLog, FixedTime};
use nara_asset::{
    AssetSlot, TextureRef,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_render_data::{AlphaEncoding2d, DynamicBlend2d, DynamicMesh2d, RenderImage2d};
use nara_scene_data::spatial::{GlobalTransform, Transform};
use std::{sync::Arc, time::Duration};

fn make_image_texture() -> TextureRef {
    TextureRef::Image(AssetSlot::inline(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![255, 255, 255, 255],
        )
        .unwrap(),
    ))
}

fn make_render_target_texture() -> TextureRef {
    TextureRef::render_target(RenderImage2d::allocate_handle().unwrap())
}

fn make_normal_slot() -> AssetSlot<ImageAsset> {
    AssetSlot::inline(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![128, 128, 255, 255],
        )
        .unwrap(),
    )
}

fn build_rich_rig() -> RigData {
    RigData {
        canvas_width: 256,
        canvas_height: 256,
        pixels_per_unit: 1.0,
        origin_px: [0.0, 0.0],
        bones: vec![
            BoneData {
                name: "root".into(),
                parent: None,
                rest: LocalBonePose::IDENTITY,
                length: 10.0,
                inherit: InheritMode::Normal,
                parent_cage: None,
            },
            BoneData {
                name: "arm".into(),
                parent: Some(0),
                rest: LocalBonePose::from_trs(10.0, 5.0, 0.0, 1.0, 1.0),
                length: 20.0,
                inherit: InheritMode::Normal,
                parent_cage: None,
            },
            BoneData {
                name: "cape_tip".into(),
                parent: Some(0),
                rest: LocalBonePose::from_trs(0.0, -10.0, 0.0, 1.0, 1.0),
                length: 16.0,
                inherit: InheritMode::Normal,
                parent_cage: None,
            },
        ],
        slots: vec![
            // Slot 0: Normal + Straight + two_color + lit (normal_page = Some(0))
            SlotData {
                name: "body".into(),
                bone: 0,
                default_attachment: Some(0),
                color: [1.0, 0.9, 0.8, 1.0],
                dark_color: [0.25, 0.1, 0.05],
                blend: BlendMode::Normal,
                clip_scope: ClipScope::None,
            },
            // Slot 1: Additive + Premultiplied
            SlotData {
                name: "glow".into(),
                bone: 1,
                default_attachment: Some(1),
                color: [1.0, 1.0, 1.0, 0.75],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Additive,
                clip_scope: ClipScope::None,
            },
            // Slot 2: Multiply + Straight
            SlotData {
                name: "shadow".into(),
                bone: 0,
                default_attachment: Some(2),
                color: [0.5, 0.5, 0.5, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Multiply,
                clip_scope: ClipScope::None,
            },
            // Slot 3: Screen + Premultiplied (mounted on spring bone cape_tip)
            SlotData {
                name: "cape".into(),
                bone: 2,
                default_attachment: Some(3),
                color: [0.8, 0.9, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Screen,
                clip_scope: ClipScope::None,
            },
            // Slot 4: Point socket attachment on arm
            SlotData {
                name: "muzzle".into(),
                bone: 1,
                default_attachment: Some(4),
                color: [1.0, 1.0, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Normal,
                clip_scope: ClipScope::None,
            },
            // Slot 5: BoundingBox attachment on root
            SlotData {
                name: "hitbox".into(),
                bone: 0,
                default_attachment: Some(5),
                color: [1.0, 1.0, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Normal,
                clip_scope: ClipScope::None,
            },
        ],
        atlas_pages: vec![
            AtlasPageData {
                width: 64,
                height: 64,
                alpha_encoding: AlphaEncoding::Straight,
                has_normal: true,
            },
            AtlasPageData {
                width: 64,
                height: 64,
                alpha_encoding: AlphaEncoding::Premultiplied,
                has_normal: false,
            },
        ],
        attachments: vec![
            AttachmentData::Region {
                name: "body_quad".into(),
                atlas_page: 0,
                normal_page: Some(0),
                corners: [[-10.0, 10.0], [10.0, 10.0], [10.0, -10.0], [-10.0, -10.0]],
                uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                sequence: None,
            },
            AttachmentData::Region {
                name: "glow_quad".into(),
                atlas_page: 1,
                normal_page: None,
                corners: [[0.0, 4.0], [8.0, 4.0], [8.0, -4.0], [0.0, -4.0]],
                uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                sequence: None,
            },
            AttachmentData::Region {
                name: "shadow_quad".into(),
                atlas_page: 0,
                normal_page: None,
                corners: [[-6.0, 2.0], [6.0, 2.0], [6.0, -2.0], [-6.0, -2.0]],
                uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                sequence: None,
            },
            AttachmentData::Region {
                name: "cape_quad".into(),
                atlas_page: 1,
                normal_page: None,
                corners: [[-4.0, 0.0], [4.0, 0.0], [4.0, -16.0], [-4.0, -16.0]],
                uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                sequence: None,
            },
            AttachmentData::Point {
                name: "muzzle_point".into(),
                position: [12.0, 3.0],
                rotation_rad: 0.5,
            },
            AttachmentData::BoundingBox {
                name: "body_box".into(),
                vertices: vec![[-10.0, -10.0], [10.0, -10.0], [10.0, 10.0], [-10.0, 10.0]],
                bones: vec![[0, 0, 0, 0]; 4],
                weights: vec![[1.0, 0.0, 0.0, 0.0]; 4],
            },
        ],
        constraints: vec![],
        clips: vec![
            ClipData {
                name: "walk".into(),
                duration: 1.0,
                tracks: vec![
                    TrackData::BoneTranslateX {
                        bone: 0,
                        curve: Curve1D {
                            keys: vec![
                                Keyframe {
                                    time: 0.0,
                                    value: 0.0,
                                    interp: CurveInterp::Linear,
                                },
                                Keyframe {
                                    time: 1.0,
                                    value: 40.0,
                                    interp: CurveInterp::Linear,
                                },
                            ],
                        },
                    },
                    TrackData::BoneRotate {
                        bone: 1,
                        curve: Curve1D {
                            keys: vec![
                                Keyframe {
                                    time: 0.0,
                                    value: 0.0,
                                    interp: CurveInterp::Linear,
                                },
                                Keyframe {
                                    time: 1.0,
                                    value: 1.0,
                                    interp: CurveInterp::Linear,
                                },
                            ],
                        },
                    },
                ],
                events: vec![EventKey {
                    time: 0.25,
                    name: "step".into(),
                    int_val: 7,
                    float_val: 0.5,
                    string_val: None,
                }],
            },
            ClipData {
                name: "nudge_add".into(),
                duration: 1.0,
                tracks: vec![TrackData::BoneTranslateY {
                    bone: 0,
                    curve: Curve1D {
                        keys: vec![
                            Keyframe {
                                time: 0.0,
                                value: 5.0,
                                interp: CurveInterp::Stepped,
                            },
                            Keyframe {
                                time: 1.0,
                                value: 5.0,
                                interp: CurveInterp::Stepped,
                            },
                        ],
                    },
                }],
                events: vec![],
            },
        ],
        params: vec![ParamData {
            name: "head_x".into(),
            min: -1.0,
            max: 1.0,
            default: 0.0,
        }],
        warp_cages: vec![],
        warp_drivers: vec![],
        blend_shapes: vec![],
        spring_chains: vec![SpringChainData {
            name: "cape_spring".into(),
            bones: vec![2],
            stiffness: 18.0,
            damping: 3.0,
            inertia: 1.0,
            reference_scale: 1.0,
            limit: 1.2,
            wind_weight: 1.0,
            gravity_weight: 1.0,
            target_param: None,
            param_scale: 1.0,
            extra_param_outputs: vec![],
            translate_weight: 0.0,
        }],
        skins: vec![SkinData {
            name: "alt".into(),
            attachments: vec![SkinEntry {
                slot: 0,
                placeholder: "body".into(),
                attachment: 2,
            }],
            required_bones: vec![],
            required_constraints: vec![],
        }],
        mix_table: Default::default(),
        param_drivers: vec![],
        clip_masks: vec![],
        state_machines: vec![],
        sub_rig_anchors: vec![],
        expressions: vec![],
        glues: vec![],
    }
}

fn build_simple_rig(quad_count: usize) -> BelugaAsset {
    let mut bones = Vec::with_capacity(quad_count.max(1));
    let mut slots = Vec::with_capacity(quad_count);
    let mut attachments = Vec::with_capacity(quad_count);
    for i in 0..quad_count.max(1) {
        bones.push(BoneData {
            name: format!("b{i}"),
            parent: None,
            rest: LocalBonePose::IDENTITY,
            length: 10.0,
            inherit: InheritMode::Normal,
            parent_cage: None,
        });
    }
    for i in 0..quad_count {
        slots.push(SlotData {
            name: format!("s{i}"),
            bone: i as u16,
            default_attachment: Some(i as u16),
            color: [1.0, 1.0, 1.0, 1.0],
            dark_color: [0.0, 0.0, 0.0],
            blend: BlendMode::Normal,
            clip_scope: ClipScope::None,
        });
        attachments.push(AttachmentData::Region {
            name: format!("q{i}"),
            atlas_page: 0,
            normal_page: None,
            corners: [[-1.0, 1.0], [1.0, 1.0], [1.0, -1.0], [-1.0, -1.0]],
            uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            sequence: None,
        });
    }
    let rig = RigData {
        canvas_width: 64,
        canvas_height: 64,
        pixels_per_unit: 1.0,
        origin_px: [0.0, 0.0],
        bones,
        slots,
        atlas_pages: vec![AtlasPageData {
            width: 32,
            height: 32,
            alpha_encoding: AlphaEncoding::Straight,
            has_normal: false,
        }],
        attachments,
        ..RigData::default()
    };
    BelugaAsset::new(
        Arc::new(rig),
        vec![BelugaPageTextures::new(make_image_texture())],
    )
    .unwrap()
}

fn build_rich_asset() -> (BelugaAsset, AssetSlot<ImageAsset>) {
    let normal = make_normal_slot();
    let pages = vec![
        BelugaPageTextures::new(make_image_texture()).with_normal(normal.clone()),
        BelugaPageTextures::new(make_render_target_texture()),
    ];
    let asset = BelugaAsset::new(Arc::new(build_rich_rig()), pages).unwrap();
    (asset, normal)
}

#[test]
fn rollback_admission_and_fixed_timeline_roundtrip_with_queued_commands() {
    let (asset, _) = build_rich_asset();
    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedTime>()
        .set_timestep(Duration::from_millis(50))
        .unwrap();

    let report = app.rollback_compatibility_report();
    assert!(report.is_rollback_ready(), "report:\n{report}");
    assert!(report.checkpointable_plugins().eq([BELUGA_SIM_PLUGIN_ID]));
    assert!(
        report
            .presentation_only_plugins()
            .eq([BELUGA_PRESENTATION_PLUGIN_ID])
    );

    let admission = app.rollback_admission();
    assert!(
        admission.admitted,
        "expected rollback admission: {admission:?}"
    );
    assert!(admission.uncovered_checkpointable_plugins.is_empty());

    let mut sim = BelugaSim::new(asset);
    sim.set_clip(0, 0, true, 0.0, MixBlend::Replace);
    sim.set_param(0, 0.4);
    let pres = BelugaPresentation::from_sim(&sim).with_wind([40.0, 0.0]);
    let entity = app.world_mut().unwrap().spawn((sim, pres)).id();

    // Advance 2 fixed ticks (100ms), then queue a new command BEFORE capturing checkpoint.
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    {
        let world = app.world_mut().unwrap();
        let mut sim_mut = world.get_mut::<BelugaSim>(entity).unwrap();
        sim_mut.set_param(0, -0.6);
        sim_mut.set_clip(1, 1, true, 0.0, MixBlend::Add);
    }

    let snapshot = app.capture_fixed_timeline().unwrap();

    // Advance 4 more fixed ticks (200ms -> crosses 0.25s step event at tick 5).
    for _ in 0..4 {
        app.update_with_delta(Duration::from_millis(50)).unwrap();
    }
    let expected_rig = app.world().get::<BelugaSim>(entity).unwrap().rig().clone();
    let expected_anim = app.world().get::<BelugaSim>(entity).unwrap().anim().clone();
    let expected_params = app
        .world()
        .get::<BelugaSim>(entity)
        .unwrap()
        .base_params()
        .to_vec();
    let expected_rev = app
        .world()
        .get::<BelugaSim>(entity)
        .unwrap()
        .pose_revision();

    // Restore timeline and mutate Tier 2 wind wildly.
    app.restore_fixed_timeline(&snapshot).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<BelugaPresentation>(entity)
        .unwrap()
        .wind = [-300.0, 200.0];

    // Replay the exact same 4 fixed ticks.
    for _ in 0..4 {
        app.update_with_delta(Duration::from_millis(50)).unwrap();
    }
    let replayed = app.world().get::<BelugaSim>(entity).unwrap();
    assert_eq!(replayed.rig(), &expected_rig);
    assert_eq!(replayed.anim(), &expected_anim);
    assert_eq!(replayed.base_params(), expected_params.as_slice());
    assert_eq!(replayed.pose_revision(), expected_rev);
}

#[test]
fn base_pose_reset_prevents_add_accumulation_and_restores_empty_and_preserves_params() {
    let (asset, _) = build_rich_asset();
    let mut sim = BelugaSim::new(asset);

    // Queue SetParam + MixBlend::Add (+5.0 on root.y).
    sim.set_param(0, 0.8);
    sim.set_clip(0, 1, true, 0.0, MixBlend::Add);

    // Step 5 times: root.y must stay 5.0 (NOT 5 * 5 = 25.0), and param must stay 0.8.
    for _ in 0..5 {
        sim.step(0.05, |_| {}, |_| {}, |e| panic!("unexpected error: {e}"))
            .unwrap();
        assert!(
            (sim.rig().local_bones[0].y - 5.0).abs() < 1e-4,
            "MixBlend::Add accumulated: {}",
            sim.rig().local_bones[0].y
        );
        assert!((sim.rig().params[0] - 0.8).abs() < 1e-5);
    }

    // SetEmpty with 0 mix should cleanly restore root.y back to rest (0.0) while keeping base_params.
    sim.set_empty(0, 0.0);
    sim.step(0.05, |_| {}, |_| {}, |e| panic!("unexpected error: {e}"))
        .unwrap();
    assert!(
        sim.rig().local_bones[0].y.abs() < 1e-4,
        "expected rest pose y=0.0 after SetEmpty, got {}",
        sim.rig().local_bones[0].y
    );
    assert!((sim.rig().params[0] - 0.8).abs() < 1e-5);
}

#[test]
fn asset_swap_to_smaller_and_larger_rig_rebuilds_presentation_without_panic() {
    let (rich_asset, _) = build_rich_asset();
    let small_asset = build_simple_rig(1);
    let large_asset = build_simple_rig(6);

    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();

    let sim = BelugaSim::new(rich_asset);
    let pres = BelugaPresentation::from_sim(&sim)
        .with_wind([12.0, -3.0])
        .with_gravity([0.0, -9.8]);
    let entity = app.world_mut().unwrap().spawn((sim, pres)).id();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<DynamicMesh2d>(entity)
            .unwrap()
            .vertices
            .len(),
        16
    );

    // Swap to smaller rig (1 quad = 4 vertices).
    *app.world_mut()
        .unwrap()
        .get_mut::<BelugaSim>(entity)
        .unwrap() = BelugaSim::new(small_asset);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<DynamicMesh2d>(entity)
            .unwrap()
            .vertices
            .len(),
        4
    );
    let pres_ref = app.world().get::<BelugaPresentation>(entity).unwrap();
    assert_eq!(pres_ref.wind, [12.0, -3.0]);
    assert_eq!(pres_ref.gravity, [0.0, -9.8]);

    // Swap to larger rig (6 quads = 24 vertices).
    *app.world_mut()
        .unwrap()
        .get_mut::<BelugaSim>(entity)
        .unwrap() = BelugaSim::new(large_asset);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<DynamicMesh2d>(entity)
            .unwrap()
            .vertices
            .len(),
        24
    );
}

#[test]
fn presentation_removal_restores_previous_mesh() {
    let small_asset = build_simple_rig(2);
    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();

    let sim = BelugaSim::new(small_asset);
    let pres = BelugaPresentation::from_sim(&sim);
    let entity = app.world_mut().unwrap().spawn((sim, pres)).id();

    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<DynamicMesh2d>(entity)
            .unwrap()
            .vertices
            .len(),
        8
    );

    // Removing BelugaPresentation must restore the previous (empty) mesh snapshot.
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<BelugaPresentation>();
    assert!(
        app.world()
            .get::<DynamicMesh2d>(entity)
            .unwrap()
            .vertices
            .is_empty()
    );
}

#[test]
fn invalid_commands_emit_failures_without_aborting_fixed_step() {
    let (asset, _) = build_rich_asset();
    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedTime>()
        .set_timestep(Duration::from_millis(50))
        .unwrap();

    let mut sim = BelugaSim::new(asset);
    sim.set_clip(0, 99, true, 0.0, MixBlend::Replace); // invalid clip
    sim.set_param(99, 0.5); // invalid param
    sim.set_param(0, f32::NAN); // non-finite value
    sim.set_skin(Some(42)); // invalid skin
    sim.combine_skins([0, 42]); // invalid skin in list
    sim.set_clip(0, 0, true, 0.0, MixBlend::Replace); // valid clip MUST still apply!

    let entity = app.world_mut().unwrap().spawn(sim).id();
    app.update_with_delta(Duration::from_millis(50)).unwrap();

    let tick = app.world().resource::<FixedTime>().tick();
    let failures = app
        .world()
        .resource::<FixedEventLog<BelugaFailure>>()
        .at(tick);
    assert_eq!(failures.len(), 5);
    assert!(matches!(failures[0].error, BelugaError::InvalidClip(99)));
    assert!(matches!(failures[1].error, BelugaError::InvalidParam(99)));
    assert!(matches!(
        failures[2].error,
        BelugaError::InvalidParamValue(_)
    ));
    assert!(matches!(failures[3].error, BelugaError::InvalidSkin(42)));
    assert!(matches!(failures[4].error, BelugaError::InvalidSkin(42)));

    // Valid clip still ran on the same tick (t = 0.05s => root.x = 2.0).
    let sim_ref = app.world().get::<BelugaSim>(entity).unwrap();
    assert!((sim_ref.rig().local_bones[0].x - 2.0).abs() < 1e-3);
}

#[test]
fn blg1_roundtrip_page_and_render_target_alpha_validation() {
    let rig = build_rich_rig();
    let bytes = encode_blg1(&rig);

    let bad_count = BelugaAsset::from_blg1(
        &bytes,
        LoadLimits::default(),
        vec![BelugaPageTextures::new(make_image_texture())],
    );
    assert!(matches!(
        bad_count,
        Err(BelugaError::PageCountMismatch {
            expected: 2,
            provided: 1
        })
    ));

    // Page 0 is Straight alpha; binding a premultiplied RenderTarget must be rejected.
    let bad_rt = BelugaAsset::from_blg1(
        &bytes,
        LoadLimits::default(),
        vec![
            BelugaPageTextures::new(make_render_target_texture()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    );
    assert!(matches!(
        bad_rt,
        Err(BelugaError::RenderTargetStraightAlpha { index: 0 })
    ));

    let ok = BelugaAsset::from_blg1(
        &bytes,
        LoadLimits::default(),
        vec![
            BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    )
    .unwrap();
    assert_eq!(ok.data().bones.len(), 3);
    assert_eq!(ok.find_bone_index("arm"), Some(1));
    assert_eq!(ok.find_clip_index("walk"), Some(0));
    assert_eq!(ok.find_param_index("head_x"), Some(0));
    assert_eq!(ok.find_skin_index("alt"), Some(0));
}

#[test]
fn inactive_bone_socket_returns_none_and_non_finite_guarded() {
    let mut rig = build_rich_rig();
    rig.skins[0].required_bones = vec![1];
    let asset = BelugaAsset::new(
        Arc::new(rig),
        vec![
            BelugaPageTextures::new(make_image_texture()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    )
    .unwrap();
    let mut sim = BelugaSim::new(asset);

    // Bone 1 is skin-required and no skin is active -> socket must be None.
    assert!(sim.socket_pose(1).is_none());

    // Activating skin 0 activates bone 1 -> socket becomes Some.
    sim.set_skin(Some(0));
    sim.step(0.0, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();
    assert!(sim.socket_pose(1).is_some());

    // Non-finite affine produces singular finite fallback.
    let bad = SocketPose2d::from_affine(Affine2d {
        a: f32::NAN,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        tx: 0.0,
        ty: 0.0,
    });
    let socket = BelugaSocket2d::from_pose(bad);
    assert!(socket.is_singular);
    assert!(socket.world_affine.is_finite());
}

#[test]
fn idle_frame_skips_redundant_mesh_publication_when_no_springs() {
    let asset = build_simple_rig(1);
    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedTime>()
        .set_timestep(Duration::from_millis(100))
        .unwrap();

    let sim = BelugaSim::new(asset);
    let pres = BelugaPresentation::from_sim(&sim);
    let entity = app.world_mut().unwrap().spawn((sim, pres)).id();

    // First frame publishes initial pose (revision = 1).
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let rev1 = app.world().get::<DynamicMesh2d>(entity).unwrap().revision;
    assert_eq!(rev1, 1);

    // Second frame has no fixed tick and no spring chains -> must skip re-publish.
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let rev2 = app.world().get::<DynamicMesh2d>(entity).unwrap().revision;
    assert_eq!(rev2, rev1);
}

#[test]
fn end_to_end_app_mesh_blends_sockets_bounds_and_rollback_isolation() {
    let (asset, normal) = build_rich_asset();

    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedTime>()
        .set_timestep(Duration::from_millis(50))
        .unwrap();

    let mut sim = BelugaSim::new(asset);
    sim.set_clip(0, 0, true, 0.0, MixBlend::Replace);
    sim.set_param(0, 0.75);
    let pres = BelugaPresentation::from_sim(&sim)
        .with_wind([80.0, 0.0])
        .with_gravity([0.0, -30.0]);

    let entity = app.world_mut().unwrap().spawn((sim, pres)).id();

    // Advance 250ms -> 5 fixed steps of 50ms.
    for _ in 0..5 {
        app.update_with_delta(Duration::from_millis(50)).unwrap();
    }

    // Verify DynamicMesh2d was auto-required and populated in PostUpdate.
    let mesh = app.world().get::<DynamicMesh2d>(entity).unwrap();
    assert!(mesh.revision > 0);
    assert_eq!(mesh.vertices.len(), 16); // 4 region quads * 4 verts
    assert_eq!(mesh.indices.len(), 24); // 4 region quads * 6 indices
    assert_eq!(mesh.draws.len(), 4);

    // Draw 0: Normal + Straight + two_color + lit + normal_texture
    let d0 = &mesh.draws[0];
    assert_eq!(d0.blend, DynamicBlend2d::Normal);
    assert_eq!(d0.alpha_encoding, AlphaEncoding2d::Straight);
    assert!(d0.two_color);
    assert!(d0.lit);
    assert_eq!(d0.normal_texture.as_ref(), Some(&normal));

    // Draw 1: Additive + Premultiplied + unlit
    let d1 = &mesh.draws[1];
    assert_eq!(d1.blend, DynamicBlend2d::Additive);
    assert_eq!(d1.alpha_encoding, AlphaEncoding2d::Premultiplied);
    assert!(!d1.two_color);
    assert!(!d1.lit);
    assert!(d1.normal_texture.is_none());

    // Draw 2: Multiply + Straight
    let d2 = &mesh.draws[2];
    assert_eq!(d2.blend, DynamicBlend2d::Multiply);
    assert_eq!(d2.alpha_encoding, AlphaEncoding2d::Straight);
    assert!(!d2.lit);

    // Draw 3: Screen + Premultiplied
    let d3 = &mesh.draws[3];
    assert_eq!(d3.blend, DynamicBlend2d::Screen);
    assert_eq!(d3.alpha_encoding, AlphaEncoding2d::Premultiplied);
    assert!(!d3.lit);

    // Verify Tier 1 authoritative state moved along `walk` (t = 0.25s => root.x = 10.0)
    // and parameter command applied.
    let sim_ref = app.world().get::<BelugaSim>(entity).unwrap();
    assert!((sim_ref.rig().params[0] - 0.75).abs() < 1e-5);
    let root_socket = sim_ref.socket_pose(0).unwrap();
    assert!((root_socket.translation.x - 10.0).abs() < 1e-3);
    assert!(!root_socket.is_singular);

    // Verify Point attachment socket pose & GlobalTransform world composition.
    let muzzle_local = sim_ref.point_socket_pose(4).unwrap();
    assert!(muzzle_local.translation.x > 20.0);
    assert!(!muzzle_local.is_singular);
    let global = GlobalTransform::from(Transform::from_xyz(100.0, 50.0, 0.0));
    let muzzle_world = muzzle_local.in_world(&global);
    assert!((muzzle_world.translation.x - (muzzle_local.translation.x + 100.0)).abs() < 1e-3);
    assert!((muzzle_world.translation.y - (muzzle_local.translation.y + 50.0)).abs() < 1e-3);

    // Verify RigBounds hit-testing moved with root.x = 10.0 (box [-10..10] -> [0..20]).
    assert_eq!(sim_ref.bounds().contains_point(10.0, 0.0), Some(5));
    assert_eq!(sim_ref.bounds().contains_point(-5.0, 0.0), None);
    assert_eq!(
        sim_ref.bounds().intersects_segment([-5.0, 0.0], [5.0, 0.0]),
        Some(5)
    );

    // Verify Tier 2 spring deflection is strictly isolated from Tier 1 authoritative rig
    // and visible via BelugaPresentation::socket_pose!
    let pres_ref = app.world().get::<BelugaPresentation>(entity).unwrap();
    let auth_cape_rot = sim_ref.rig().eval_bones[2].rotation_rad;
    let pres_cape_rot = pres_ref.pres_rig().eval_bones[2].rotation_rad;
    assert_eq!(auth_cape_rot, 0.0);
    assert!(
        pres_cape_rot.abs() > 1e-3,
        "expected Tier 2 spring deflection on cape_tip, got {pres_cape_rot}"
    );
    let pres_cape_socket = pres_ref.socket_pose(2).unwrap();
    assert!(pres_cape_socket.rotation_rad.abs() > 1e-3);

    // Capture Tier 1 snapshot at tick 5.
    let snap = sim_ref.capture_tier1();

    // Advance 4 more ticks (200ms) with heavy wind/springs, recording expected state at tick 9.
    for _ in 0..4 {
        app.update_with_delta(Duration::from_millis(50)).unwrap();
    }
    let expected_rig = app.world().get::<BelugaSim>(entity).unwrap().rig().clone();
    let expected_anim = app.world().get::<BelugaSim>(entity).unwrap().anim().clone();

    // Roll back Tier 1 to tick 5 while mutating Tier 2 wind wildly to prove zero Tier 2 -> Tier 1 leakage.
    {
        let world = app.world_mut().unwrap();
        let mut sim_mut = world.get_mut::<BelugaSim>(entity).unwrap();
        assert!(sim_mut.restore_tier1(&snap));
        let mut pres_mut = world.get_mut::<BelugaPresentation>(entity).unwrap();
        pres_mut.wind = [-250.0, 120.0];
        pres_mut.compensate_rollback_shift([-8.0, 0.0]);
    }

    // Re-simulate the exact same 4 fixed ticks.
    for _ in 0..4 {
        app.update_with_delta(Duration::from_millis(50)).unwrap();
    }
    let replayed_sim = app.world().get::<BelugaSim>(entity).unwrap();
    assert_eq!(replayed_sim.rig(), &expected_rig);
    assert_eq!(replayed_sim.anim(), &expected_anim);
}

#[test]
fn assets_handle_and_hot_reload_rebuilds_sim_and_republishes_mesh() {
    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();
    app.world_mut()
        .unwrap()
        .insert_resource(FixedTime::from_hz(20.0).unwrap());

    let tex_a = make_image_texture();
    let tex_b = TextureRef::Image(AssetSlot::inline(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![32, 200, 255, 255],
        )
        .unwrap(),
    ));
    let normal_a = make_normal_slot();

    let rig_v1 = Arc::new(build_rich_rig());
    let asset_v1 = BelugaAsset::new(
        Arc::clone(&rig_v1),
        vec![
            BelugaPageTextures::new(tex_a.clone()).with_normal(normal_a.clone()),
            BelugaPageTextures::new(tex_a.clone()),
        ],
    )
    .unwrap();

    let handle = nara_asset::allocate_anonymous_handle::<BelugaAsset>().unwrap();
    assert!(matches!(
        BelugaSim::with_handle(
            handle,
            app.world().resource::<nara_asset::Assets<BelugaAsset>>()
        ),
        Err(BelugaError::MissingAsset)
    ));

    app.world_mut()
        .unwrap()
        .resource_mut::<nara_asset::Assets<BelugaAsset>>()
        .insert(handle, asset_v1.clone());

    let mut sim = BelugaSim::with_handle(
        handle,
        app.world().resource::<nara_asset::Assets<BelugaAsset>>(),
    )
    .unwrap();
    assert_eq!(sim.source_handle(), Some(handle));
    sim.set_param(0, 0.8);
    sim.set_clip(0, 0, true, 0.0, MixBlend::First);
    let pres = BelugaPresentation::from_sim(&sim);
    let entity = app.world_mut().unwrap().spawn((sim, pres)).id();

    app.update_with_delta(Duration::from_millis(50)).unwrap();
    let rev_v1 = app.world().get::<DynamicMesh2d>(entity).unwrap().revision;
    assert!(rev_v1 > 0);
    assert_eq!(
        app.world().get::<DynamicMesh2d>(entity).unwrap().draws[0].texture,
        tex_a
    );

    // 1. Hot-reload page textures only (same Arc<RigData>) -> DynamicMesh2d must republish with tex_b.
    let asset_v1_retextured = BelugaAsset::new(
        Arc::clone(&rig_v1),
        vec![
            BelugaPageTextures::new(tex_b.clone()).with_normal(normal_a.clone()),
            BelugaPageTextures::new(tex_b.clone()),
        ],
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_asset::Assets<BelugaAsset>>()
        .insert(handle, asset_v1_retextured);

    app.update_with_delta(Duration::from_millis(50)).unwrap();
    let mesh_retextured = app.world().get::<DynamicMesh2d>(entity).unwrap();
    assert!(mesh_retextured.revision > rev_v1);
    assert_eq!(mesh_retextured.draws[0].texture, tex_b);
    let rev_retextured = mesh_retextured.revision;

    // 2. Hot-reload with a brand new Arc<RigData> (1 slot instead of 4 drawable slots, new param default).
    let mut rig_v2 = build_rich_rig();
    rig_v2.slots.truncate(1);
    rig_v2.params[0].default = 0.25;
    let rig_v2 = Arc::new(rig_v2);
    let asset_v2 = BelugaAsset::new(
        Arc::clone(&rig_v2),
        vec![
            BelugaPageTextures::new(tex_b.clone()).with_normal(normal_a),
            BelugaPageTextures::new(tex_b.clone()),
        ],
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_asset::Assets<BelugaAsset>>()
        .insert(handle, asset_v2);

    // Queue a stale command before hot-reload to ensure rebuild clears old-rig commands cleanly.
    app.world_mut()
        .unwrap()
        .get_mut::<BelugaSim>(entity)
        .unwrap()
        .set_param(0, 0.9);

    app.update_with_delta(Duration::from_millis(50)).unwrap();

    let sim_v2 = app.world().get::<BelugaSim>(entity).unwrap();
    assert!(Arc::ptr_eq(&sim_v2.rig().data, &rig_v2));
    assert_eq!(sim_v2.base_params(), &[0.25]);
    assert!((sim_v2.rig().params[0] - 0.25).abs() < 1e-6);

    let pres_v2 = app.world().get::<BelugaPresentation>(entity).unwrap();
    assert!(Arc::ptr_eq(&pres_v2.pres_rig().data, &rig_v2));

    let mesh_v2 = app.world().get::<DynamicMesh2d>(entity).unwrap();
    assert!(mesh_v2.revision > rev_retextured);
    assert_eq!(mesh_v2.draws.len(), 1);
    assert_eq!(mesh_v2.vertices.len(), 4);
    assert_eq!(mesh_v2.indices.len(), 6);
}

#[test]
fn texture_only_hot_reload_preserves_fixed_checkpoint_and_republishes_mesh() {
    use nara_app::{FixedBytes, FixedCheckpoint};

    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();
    app.world_mut()
        .unwrap()
        .insert_resource(FixedTime::from_hz(20.0).unwrap());

    let tex_a = make_image_texture();
    let tex_b = TextureRef::Image(AssetSlot::inline(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![255, 64, 128, 255],
        )
        .unwrap(),
    ));
    let normal = make_normal_slot();

    let mut rig = build_rich_rig();
    rig.spring_chains.clear();
    let rig = Arc::new(rig);

    let asset_a = BelugaAsset::new(
        Arc::clone(&rig),
        vec![
            BelugaPageTextures::new(tex_a.clone()).with_normal(normal.clone()),
            BelugaPageTextures::new(tex_a.clone()),
        ],
    )
    .unwrap();
    let handle = nara_asset::allocate_anonymous_handle::<BelugaAsset>().unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_asset::Assets<BelugaAsset>>()
        .insert(handle, asset_a);

    let sim = BelugaSim::with_handle(
        handle,
        app.world().resource::<nara_asset::Assets<BelugaAsset>>(),
    )
    .unwrap();
    let pres = BelugaPresentation::from_sim(&sim);
    let entity = app.world_mut().unwrap().spawn((sim, pres)).id();

    // Advance one fixed tick so initial mesh is published.
    app.update_with_delta(Duration::from_millis(50)).unwrap();

    let before_sim = app.world().get::<BelugaSim>(entity).unwrap().clone();
    let before_pose_rev = before_sim.pose_revision();
    let before_asset_rev = before_sim.asset_revision();
    let before_mesh_rev = app.world().get::<DynamicMesh2d>(entity).unwrap().revision;
    let mut before_encoder = FixedBytes::new(&|_| None);
    before_sim.encode(app.world(), entity, &mut before_encoder);
    let before_bytes = before_encoder.try_finish().unwrap();

    // Hot-reload textures only (same Arc<RigData>) and run a zero-dt frame so FixedUpdate does not step.
    let asset_b = BelugaAsset::new(
        Arc::clone(&rig),
        vec![
            BelugaPageTextures::new(tex_b.clone()).with_normal(normal),
            BelugaPageTextures::new(tex_b.clone()),
        ],
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_asset::Assets<BelugaAsset>>()
        .insert(handle, asset_b);
    app.update_with_delta(Duration::ZERO).unwrap();

    let after_sim = app.world().get::<BelugaSim>(entity).unwrap();
    let mut after_encoder = FixedBytes::new(&|_| None);
    after_sim.encode(app.world(), entity, &mut after_encoder);
    let after_bytes = after_encoder.try_finish().unwrap();

    // Tier 1 checkpoint state and pose_revision are completely untouched by texture-only hot-reload.
    assert_eq!(after_sim.pose_revision(), before_pose_rev);
    assert!(after_sim.same_fixed_state(&before_sim));
    assert_eq!(after_bytes, before_bytes);

    // Tier 2 presentation still detected asset_revision change and republished DynamicMesh2d.
    assert_eq!(after_sim.asset_revision(), before_asset_rev + 1);
    let after_mesh = app.world().get::<DynamicMesh2d>(entity).unwrap();
    assert!(after_mesh.revision > before_mesh_rev);
    assert_eq!(after_mesh.draws[0].texture, tex_b);
}

#[test]
fn state_machine_triggers_exit_time_and_fixed_checkpoint_rollback() {
    let mut rig = build_rich_rig();
    rig.state_machines = vec![StateMachineData {
        states: vec![
            StateNodeData {
                name: "idle".into(),
                clip: 0,
                looping: true,
                speed: 1.0,
                transitions: vec![StateTransition {
                    to_state: 1,
                    mix_duration: 0.1,
                    conditions: vec![TransitionCondition::Trigger { trigger: 0 }],
                }],
            },
            StateNodeData {
                name: "action".into(),
                clip: 1,
                looping: false,
                speed: 2.0,
                transitions: vec![StateTransition {
                    to_state: 0,
                    mix_duration: 0.05,
                    conditions: vec![TransitionCondition::ExitTime {
                        normalized_time: 0.5,
                    }],
                }],
            },
        ],
        initial_state: 0,
        trigger_count: 1,
        track_index: 0,
    }];
    let asset = BelugaAsset::new(
        Arc::new(rig),
        vec![
            BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    )
    .unwrap();

    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedTime>()
        .set_timestep(Duration::from_millis(50))
        .unwrap();

    let sim = BelugaSim::new(asset);
    assert_eq!(sim.state_machines().len(), 1);
    assert_eq!(sim.state_machines()[0].current_state, 0);
    let entity = app.world_mut().unwrap().spawn(sim).id();

    // Tick 1: initializes state machine in state 0.
    app.update_with_delta(Duration::from_millis(50)).unwrap();
    assert_eq!(
        app.world()
            .get::<BelugaSim>(entity)
            .unwrap()
            .state_machines()[0]
            .current_state,
        0
    );

    // Queue FireTrigger BEFORE capturing fixed timeline snapshot.
    app.world_mut()
        .unwrap()
        .get_mut::<BelugaSim>(entity)
        .unwrap()
        .fire_trigger(0, 0);
    let timeline_snap = app.capture_fixed_timeline().unwrap();
    let tier1_snap = app
        .world()
        .get::<BelugaSim>(entity)
        .unwrap()
        .capture_tier1();

    // Tick 2: trigger fires -> transitions to state 1 (clip 1, speed 2.0, duration 1.0).
    app.update_with_delta(Duration::from_millis(50)).unwrap();
    assert_eq!(
        app.world()
            .get::<BelugaSim>(entity)
            .unwrap()
            .state_machines()[0]
            .current_state,
        1
    );

    // Ticks 3..7 (5 * 50ms * speed 2.0 = 0.5s >= ExitTime 0.5) -> transitions back to state 0!
    for _ in 0..5 {
        app.update_with_delta(Duration::from_millis(50)).unwrap();
    }
    let expected = app.world().get::<BelugaSim>(entity).unwrap().clone();
    assert_eq!(expected.state_machines()[0].current_state, 0);

    // Restore via FixedCheckpoint timeline and replay all 6 ticks -> must be bit-exact!
    app.restore_fixed_timeline(&timeline_snap).unwrap();
    for _ in 0..6 {
        app.update_with_delta(Duration::from_millis(50)).unwrap();
    }
    let replayed = app.world().get::<BelugaSim>(entity).unwrap();
    assert_eq!(replayed.state_machines(), expected.state_machines());
    assert_eq!(replayed.rig(), expected.rig());
    assert_eq!(replayed.anim(), expected.anim());

    // Also verify manual capture_tier1 / restore_tier1 roundtrip.
    {
        let world = app.world_mut().unwrap();
        let mut sim_mut = world.get_mut::<BelugaSim>(entity).unwrap();
        assert!(sim_mut.restore_tier1(&tier1_snap));
    }
    for _ in 0..6 {
        app.update_with_delta(Duration::from_millis(50)).unwrap();
    }
    let replayed_manual = app.world().get::<BelugaSim>(entity).unwrap();
    assert_eq!(replayed_manual.state_machines(), expected.state_machines());
    assert_eq!(replayed_manual.rig(), expected.rig());
}

#[test]
fn inertial_clip_command_and_invalid_state_machine_trigger_validation() {
    let (asset, _) = build_rich_asset();
    let mut sim = BelugaSim::new(asset);

    // Start clip 0, advance halfway, then switch inertially to clip 1.
    sim.set_clip(0, 0, true, 0.0, MixBlend::First);
    sim.step(0.25, |_| {}, |_| {}, |e| panic!("unexpected error: {e}"))
        .unwrap();
    let x_before = sim.rig().local_bones[0].x;
    assert!((x_before - 10.0).abs() < 1e-3);

    sim.set_clip_inertial(0, 1, true, 0.2);
    sim.step(0.05, |_| {}, |_| {}, |e| panic!("unexpected error: {e}"))
        .unwrap();
    // Inertialization decays smoothly from x=10 toward 0 rather than snapping instantly.
    assert!(
        sim.rig().local_bones[0].x > 1.0 && sim.rig().local_bones[0].x < x_before,
        "expected smooth inertial decay from {x_before}, got {}",
        sim.rig().local_bones[0].x
    );

    // Invalid machine/trigger/inertial args emit errors without aborting the tick.
    sim.fire_trigger(0, 0);
    sim.set_clip_inertial(0, 99, true, 0.2);
    sim.set_clip_inertial(0, 0, true, -0.5);
    let mut errors = Vec::new();
    sim.step(0.05, |_| {}, |_| {}, |e| errors.push(e)).unwrap();
    assert_eq!(errors.len(), 3);
    assert!(matches!(errors[0], BelugaError::InvalidStateMachine(0)));
    assert!(matches!(errors[1], BelugaError::InvalidClip(99)));
    assert!(matches!(errors[2], BelugaError::InvalidMixDuration(_)));
}

#[test]
fn sub_rig_anchors_and_mount_pose_follow_parent_bone() {
    let mut rig = build_rich_rig();
    rig.sub_rig_anchors = vec![SubRigAnchorData {
        name: "weapon_hand".into(),
        bone: 1,
        draw_order_slot: 1,
        mask_id_offset: 8,
        group_id_offset: 4,
    }];
    let asset = BelugaAsset::new(
        Arc::new(rig),
        vec![
            BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    )
    .unwrap();
    assert_eq!(asset.sub_rig_anchors().len(), 1);
    assert_eq!(asset.find_sub_rig_anchor_index("weapon_hand"), Some(0));
    assert_eq!(asset.find_sub_rig_anchor_index("missing"), None);

    let mut sim = BelugaSim::new(asset);
    let rest_mount = sim.sub_rig_mount_pose(0).unwrap();
    assert!((rest_mount.translation.x - 10.0).abs() < 1e-4);
    assert!((rest_mount.translation.y - 5.0).abs() < 1e-4);
    assert!(sim.sub_rig_mount_pose(1).is_none());

    // Step walk clip (t = 0.25s => root.x = 10.0, arm rotates by 0.25 rad).
    sim.set_clip(0, 0, true, 0.0, MixBlend::First);
    sim.step(0.25, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();
    let moved_mount = sim.sub_rig_mount_pose(0).unwrap();
    assert!((moved_mount.translation.x - 20.0).abs() < 1e-3);
    assert!((moved_mount.rotation_rad - 0.25).abs() < 1e-3);
}

#[test]
fn blg1_asset_loader_decodes_bundle_registers_image_deps_and_fails_closed() {
    use nara_asset::{
        AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        prepare_asset,
        source::{MemoryAssetSource, asset_product_path},
    };
    use nara_core::AssetId;

    let rig = build_rich_rig();
    let blg_bytes = encode_blg1(&rig);

    let rig_id = AssetId::try_from_bytes([1; 16]).unwrap();
    let page0_albedo = AssetId::try_from_bytes([2; 16]).unwrap();
    let page0_normal = AssetId::try_from_bytes([3; 16]).unwrap();
    let page1_albedo = AssetId::try_from_bytes([4; 16]).unwrap();

    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_product_path(AssetProductRef::primary(rig_id)),
            blg_bytes,
        )
        .unwrap();
    for img in [page0_albedo, page0_normal, page1_albedo] {
        files
            .insert(
                &asset_product_path(AssetProductRef::primary(img)),
                vec![0u8; 4],
            )
            .unwrap();
    }
    let source = RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Cooked,
        files,
        [
            (AssetProductRef::primary(rig_id), NpakEntryKind::Raw),
            (AssetProductRef::primary(page0_albedo), NpakEntryKind::Image),
            (AssetProductRef::primary(page0_normal), NpakEntryKind::Image),
            (AssetProductRef::primary(page1_albedo), NpakEntryKind::Image),
        ],
    );

    // 1. Default loader without page resolver fails closed on multi-page rig.
    let Err(err) = prepare_asset(&source, rig_id, &BelugaBlg1Loader::default()) else {
        panic!("expected default BelugaBlg1Loader to reject multi-page rig without resolver");
    };
    assert!(matches!(err, AssetLoadError::Decode { .. }));

    // 2. Configured page resolver decodes BLG1 and registers all 3 hard Image dependencies.
    let loader = BelugaBlg1Loader::new().with_page_resolver(move |product_ref, page_idx, _page| {
        assert_eq!(*product_ref, AssetProductRef::primary(rig_id));
        match page_idx {
            0 => Some(
                BelugaPageTextures::new(AssetProductRef::primary(page0_albedo))
                    .with_normal(AssetSlot::from(AssetProductRef::primary(page0_normal))),
            ),
            1 => Some(BelugaPageTextures::new(AssetProductRef::primary(
                page1_albedo,
            ))),
            _ => None,
        }
    });
    let prepared = prepare_asset(&source, rig_id, &loader).unwrap();
    assert_eq!(prepared.value().data().bones.len(), 3);
    assert_eq!(prepared.value().pages().len(), 2);
    assert!(
        prepared
            .dependencies()
            .contains(&AssetProductRef::primary(page0_albedo))
    );
    assert!(
        prepared
            .dependencies()
            .contains(&AssetProductRef::primary(page0_normal))
    );
    assert!(
        prepared
            .dependencies()
            .contains(&AssetProductRef::primary(page1_albedo))
    );
}

#[test]
fn exit_time_transition_preserves_outgoing_clip_events_and_transitions_cleanly() {
    let mut rig = build_rich_rig();
    // Clip 0 ("walk", duration 1.0) fires EventKey("step") at t = 0.25s.
    rig.state_machines = vec![StateMachineData {
        states: vec![
            StateNodeData {
                name: "walk".into(),
                clip: 0,
                looping: true,
                speed: 1.0,
                transitions: vec![StateTransition {
                    to_state: 1,
                    mix_duration: 0.0,
                    conditions: vec![TransitionCondition::ExitTime {
                        normalized_time: 0.25,
                    }],
                }],
            },
            StateNodeData {
                name: "nudge".into(),
                clip: 1,
                looping: true,
                speed: 1.0,
                transitions: vec![],
            },
        ],
        initial_state: 0,
        trigger_count: 0,
        track_index: 0,
    }];
    let asset = BelugaAsset::new(
        Arc::new(rig),
        vec![
            BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    )
    .unwrap();
    let mut sim = BelugaSim::new(asset);

    let mut fired_events = Vec::new();
    for _ in 0..5 {
        sim.step(
            0.05,
            |ev| fired_events.push(ev),
            |_| {},
            |e| panic!("unexpected error: {e}"),
        )
        .unwrap();
    }

    assert_eq!(sim.state_machines()[0].current_state, 1);
    assert_eq!(
        fired_events.len(),
        1,
        "expected 'step' event at t=0.25s to fire before ExitTime=0.25 replaced walk"
    );
    assert_eq!(fired_events[0].clip, 0);
    assert_eq!(fired_events[0].event_index, 0);
}

#[test]
fn restore_tier1_rejects_invalid_state_machine_snapshot_atomically() {
    let mut rig = build_rich_rig();
    rig.state_machines = vec![StateMachineData {
        states: vec![StateNodeData {
            name: "idle".into(),
            clip: 0,
            looping: true,
            speed: 1.0,
            transitions: vec![],
        }],
        initial_state: 0,
        trigger_count: 1,
        track_index: 0,
    }];
    let asset = BelugaAsset::new(
        Arc::new(rig),
        vec![
            BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    )
    .unwrap();
    let mut sim = BelugaSim::new(asset);
    sim.set_param(0, 0.42);
    sim.step(0.1, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();

    let expected_rev = sim.pose_revision();
    let expected_sm = sim.state_machines().to_vec();
    let expected_params = sim.base_params().to_vec();

    // Out-of-bounds current_state must be rejected without mutating BelugaSim.
    let mut bad_state = sim.capture_tier1();
    bad_state.pose_revision = 999;
    bad_state.base_params[0] = -0.9;
    bad_state.state_machines[0].current_state = 7;
    assert!(!sim.restore_tier1(&bad_state));
    assert_eq!(sim.pose_revision(), expected_rev);
    assert_eq!(sim.state_machines(), expected_sm.as_slice());
    assert_eq!(sim.base_params(), expected_params.as_slice());

    // Non-finite (NaN) or negative state_time must also be rejected atomically.
    for bad_time in [f32::NAN, f32::INFINITY, -0.01] {
        let mut bad_snap = sim.capture_tier1();
        bad_snap.pose_revision = 777;
        bad_snap.state_machines[0].state_time = bad_time;
        assert!(!sim.restore_tier1(&bad_snap));
        assert_eq!(sim.pose_revision(), expected_rev);
        assert_eq!(sim.state_machines(), expected_sm.as_slice());
    }
}

#[test]
fn expression_mixer_commands_fade_rollback_and_reexports() {
    use crate::{
        BreathController, ExpressionBlend, EyeBlinkController, LipSyncController, LookAtController,
    };
    use beluga_core::{ExpressionData, ExpressionParamOp};

    // Smoke-check re-exported portrait controllers compile directly from `nara_beluga`.
    let _breath = BreathController::default();
    let _blink = EyeBlinkController::default();
    let _lip = LipSyncController::default();
    let _look = LookAtController::default();

    let mut rig = build_rich_rig();
    rig.expressions = vec![
        ExpressionData {
            name: "smile".into(),
            fade_in: 0.4,
            fade_out: 0.2,
            ops: vec![ExpressionParamOp {
                param: 0,
                value: 0.8,
                blend: ExpressionBlend::Overwrite,
            }],
        },
        ExpressionData {
            name: "add_bump".into(),
            fade_in: 0.0,
            fade_out: 0.0,
            ops: vec![ExpressionParamOp {
                param: 0,
                value: 0.15,
                blend: ExpressionBlend::Add,
            }],
        },
    ];
    let asset = BelugaAsset::new(
        Arc::new(rig),
        vec![
            BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    )
    .unwrap();
    assert_eq!(asset.find_expression_index("smile"), Some(0));
    assert_eq!(asset.find_expression_index("add_bump"), Some(1));
    assert_eq!(asset.find_expression_index("missing"), None);

    let mut sim = BelugaSim::new(asset);
    sim.set_expression(0);
    sim.step(0.2, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();
    assert!((sim.expressions().weight(0) - 0.5).abs() < 1e-5);
    assert!((sim.rig().params[0] - 0.4).abs() < 1e-5);

    // Invalid expression index reports BelugaError::InvalidExpression without aborting tick.
    let mut errors = Vec::new();
    sim.set_expression(9);
    sim.step(0.0, |_| {}, |_| {}, |e| errors.push(e)).unwrap();
    assert_eq!(
        errors,
        vec![BelugaError::InvalidExpression { index: 9, len: 2 }]
    );

    // Rollback snapshot + replay must reproduce bit-identical expression weights and params.
    let snap = sim.capture_tier1();
    sim.add_expression(1);
    sim.step(0.2, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();
    assert!((sim.expressions().weight(0) - 1.0).abs() < 1e-5);
    assert!((sim.expressions().weight(1) - 1.0).abs() < 1e-5);
    assert!((sim.rig().params[0] - 0.95).abs() < 1e-5);
    let expected_params = sim.rig().params.clone();

    assert!(sim.restore_tier1(&snap));
    assert!((sim.expressions().weight(0) - 0.5).abs() < 1e-5);
    assert_eq!(sim.expressions().weight(1), 0.0);
    sim.add_expression(1);
    sim.step(0.2, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();
    assert_eq!(sim.rig().params, expected_params);

    // ClearExpression / ClearExpressions fade out cleanly.
    sim.clear_expression(1);
    sim.step(0.0, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();
    assert_eq!(sim.expressions().weight(1), 0.0);
    sim.clear_expressions();
    sim.step(0.2, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();
    assert_eq!(sim.expressions().weight(0), 0.0);
}

#[test]
fn expression_overwrite_overlays_clip_animated_param() {
    use crate::ExpressionBlend;
    use beluga_core::{ExpressionData, ExpressionParamOp};

    let mut rig = build_rich_rig();
    rig.clips.push(ClipData {
        name: "param_anim".into(),
        duration: 1.0,
        tracks: vec![TrackData::Param {
            param: 0,
            curve: Curve1D {
                keys: vec![
                    Keyframe {
                        time: 0.0,
                        value: -0.6,
                        interp: CurveInterp::Stepped,
                    },
                    Keyframe {
                        time: 1.0,
                        value: -0.6,
                        interp: CurveInterp::Stepped,
                    },
                ],
            },
        }],
        events: vec![],
    });
    let param_clip = (rig.clips.len() - 1) as u16;
    rig.expressions = vec![ExpressionData {
        name: "force_positive".into(),
        fade_in: 0.0,
        fade_out: 0.0,
        ops: vec![ExpressionParamOp {
            param: 0,
            value: 0.75,
            blend: ExpressionBlend::Overwrite,
        }],
    }];
    let asset = BelugaAsset::new(
        Arc::new(rig),
        vec![
            BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    )
    .unwrap();
    let mut sim = BelugaSim::new(asset);
    sim.set_clip(0, param_clip, true, 0.0, MixBlend::First);
    sim.step(0.1, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();
    assert!((sim.rig().params[0] - (-0.6)).abs() < 1e-5);

    // Activating an Overwrite expression must override the clip's TrackData::Param value.
    sim.set_expression(0);
    sim.step(0.1, |_| {}, |_| {}, |e| panic!("{e}")).unwrap();
    assert!((sim.rig().params[0] - 0.75).abs() < 1e-5);
}

#[test]
fn tier_c_masked_draw_binds_mask_texture_and_fails_closed_when_missing() {
    let mut rig = build_rich_rig();
    rig.slots[0].clip_scope = ClipScope::MaskedDraw {
        mask_id: 0,
        invert: true,
    };
    let pages = vec![
        BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
        BelugaPageTextures::new(make_render_target_texture()),
    ];
    let unbound_asset = BelugaAsset::new(Arc::new(rig.clone()), pages.clone()).unwrap();
    let unbound_sim = BelugaSim::new(unbound_asset.clone());
    let mut scratch = BelugaRenderScratch::new();
    let mut mesh = DynamicMesh2d::default();
    assert_eq!(
        scratch.sync(unbound_sim.rig(), &unbound_asset, &mut mesh),
        Err(BelugaError::MissingMask { mask_id: 0 })
    );

    let mask_tex = make_image_texture();
    let bound_asset =
        unbound_asset.with_mask_texture_bounds(0, mask_tex.clone(), [-10.0, -10.0, 10.0, 10.0]);
    let bound_sim = BelugaSim::new(bound_asset.clone());
    scratch
        .sync(bound_sim.rig(), &bound_asset, &mut mesh)
        .unwrap();
    assert_eq!(mesh.draws[0].mask_texture, Some(mask_tex.clone()));
    assert!(mesh.draws[0].mask_invert);
    assert_eq!(
        mesh.draws[0].mask_uv_bounds,
        Some([-10.0, -10.0, 10.0, 10.0])
    );

    // Rebinding with `with_mask_texture` must clear stale `mask_uv_bounds`.
    let rebound_asset = bound_asset.with_mask_texture(0, mask_tex.clone());
    assert_eq!(rebound_asset.mask_uv_bounds(0), None);
    let rebound_sim = BelugaSim::new(rebound_asset.clone());
    scratch
        .sync(rebound_sim.rig(), &rebound_asset, &mut mesh)
        .unwrap();
    assert_eq!(mesh.draws[0].mask_texture, Some(mask_tex));
    assert_eq!(mesh.draws[0].mask_uv_bounds, None);

    // IsolatedGroup remains fail-closed until full offscreen group compositing is added.
    rig.slots[0].clip_scope = ClipScope::IsolatedGroup { group_id: 1 };
    let iso_asset = BelugaAsset::new(Arc::new(rig), pages)
        .unwrap()
        .with_mask_texture(0, make_image_texture());
    let iso_sim = BelugaSim::new(iso_asset.clone());
    assert_eq!(
        scratch.sync(iso_sim.rig(), &iso_asset, &mut mesh),
        Err(BelugaError::UnsupportedClipScope(
            ClipScope::IsolatedGroup { group_id: 1 }
        ))
    );
}

#[test]
fn dynamic_mask_source_syncs_deformed_slots_aabb_and_lifecycle() {
    let mut rig = build_rich_rig();
    rig.clip_masks.push(ClipMaskData {
        mask_id: 0,
        source_slots: vec![0],
        invert: false,
        isolated_group: false,
    });
    let mask_rt = RenderImage2d::allocate_handle().unwrap();
    let rt_bounds = [-100.0, -100.0, 100.0, 100.0];
    let mut asset = BelugaAsset::new(
        Arc::new(rig),
        vec![
            BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
            BelugaPageTextures::new(make_render_target_texture()),
        ],
    )
    .unwrap();
    asset.bind_dynamic_mask_rt(0, mask_rt, rt_bounds);
    assert_eq!(
        asset.mask_texture(0),
        Some(&TextureRef::render_target(mask_rt))
    );
    assert_eq!(asset.mask_uv_bounds(0), Some(rt_bounds));

    // Direct BelugaRenderScratch::sync_mask_source emits only source_slots (unlit, normal blend)
    // and fails closed for undefined mask_id.
    let sim = BelugaSim::new(asset.clone());
    let mut scratch = BelugaRenderScratch::new();
    let mut mask_mesh = DynamicMesh2d::default();
    assert_eq!(
        scratch.sync_mask_source(sim.rig(), 99, &asset, &mut mask_mesh),
        Err(BelugaError::MissingMaskDefinition { mask_id: 99 })
    );
    let rest_bounds = scratch
        .sync_mask_source(sim.rig(), 0, &asset, &mut mask_mesh)
        .unwrap()
        .expect("mask source slot 0 should produce non-empty AABB");
    assert_eq!(mask_mesh.draws.len(), 1);
    assert_eq!(mask_mesh.draws[0].blend, DynamicBlend2d::Normal);
    assert!(!mask_mesh.draws[0].lit);
    assert!(mask_mesh.draws[0].normal_texture.is_none());
    assert!(mask_mesh.draws[0].mask_texture.is_none());
    assert!(!mask_mesh.draws[0].two_color);

    // End-to-end App sync: BelugaMaskSource follows owner bone animation every frame,
    // skips redundant writes when idle, and clears when owner despawns.
    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();
    app.world_mut()
        .unwrap()
        .insert_resource(FixedTime::from_hz(10.0).unwrap());

    let world = app.world_mut().unwrap();
    let pres = BelugaPresentation::from_sim(&sim);
    let owner = world.spawn((sim, pres)).id();
    let mask_entity = world.spawn(BelugaMaskSource::new(owner, 0)).id();

    app.update_with_delta(Duration::from_millis(100)).unwrap();
    let (bounds_a, snap_a) = {
        let world = app.world();
        let src = world.get::<BelugaMaskSource>(mask_entity).unwrap();
        let mesh = world.get::<DynamicMesh2d>(mask_entity).unwrap();
        assert_eq!(src.owner(), owner);
        assert_eq!(src.mask_id(), 0);
        assert_eq!(mesh.draws.len(), 1);
        (src.last_bounds().unwrap(), mesh.snapshot())
    };
    assert_eq!(bounds_a, rest_bounds);

    // Play the "walk" clip which translates bone 0 along +X by +40 over 1.0s.
    app.world_mut()
        .unwrap()
        .get_mut::<BelugaSim>(owner)
        .unwrap()
        .set_clip(0, 0, false, 0.0, MixBlend::First);
    for _ in 0..5 {
        app.update_with_delta(Duration::from_millis(100)).unwrap();
    }
    let (bounds_b, snap_b) = {
        let world = app.world();
        let src = world.get::<BelugaMaskSource>(mask_entity).unwrap();
        let mesh = world.get::<DynamicMesh2d>(mask_entity).unwrap();
        (src.last_bounds().unwrap(), mesh.snapshot())
    };
    assert!(!Arc::ptr_eq(&snap_a, &snap_b));
    assert!(
        bounds_b[0] > bounds_a[0] + 10.0 && bounds_b[2] > bounds_a[2] + 10.0,
        "expected mask AABB to translate +X with bone 0: before={bounds_a:?} after={bounds_b:?}"
    );

    // Despawning owner clears stale mask geometry on the next frame.
    app.world_mut().unwrap().despawn(owner);
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    {
        let world = app.world();
        let src = world.get::<BelugaMaskSource>(mask_entity).unwrap();
        let mesh = world.get::<DynamicMesh2d>(mask_entity).unwrap();
        assert_eq!(src.last_bounds(), None);
        assert!(mesh.draws.is_empty());
        assert!(mesh.vertices.is_empty());
    }
}

#[test]
fn dynamic_mask_source_updates_on_matching_revision_asset_swap_and_preserves_host_mesh() {
    let make_mask_asset = |offset_x: f32| {
        let mut rig = build_rich_rig();
        rig.spring_chains.clear();
        rig.attachments[0] = AttachmentData::Region {
            name: "shifted".into(),
            atlas_page: 0,
            normal_page: None,
            corners: [
                [offset_x - 10.0, 10.0],
                [offset_x + 10.0, 10.0],
                [offset_x + 10.0, -10.0],
                [offset_x - 10.0, -10.0],
            ],
            uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            sequence: None,
        };
        rig.clip_masks.push(ClipMaskData {
            mask_id: 0,
            source_slots: vec![0],
            invert: false,
            isolated_group: false,
        });
        BelugaAsset::new(
            Arc::new(rig),
            vec![
                BelugaPageTextures::new(make_image_texture()).with_normal(make_normal_slot()),
                BelugaPageTextures::new(make_render_target_texture()),
            ],
        )
        .unwrap()
    };

    let mut app = App::new();
    app.add_plugins(BelugaPlugins).unwrap();
    app.world_mut()
        .unwrap()
        .insert_resource(FixedTime::from_hz(10.0).unwrap());

    let asset_a = make_mask_asset(0.0);
    let sim_a = BelugaSim::new(asset_a);
    let pres_a = BelugaPresentation::from_sim(&sim_a);

    // Seed mask_entity with an existing host-authored DynamicMesh2d before attaching BelugaMaskSource.
    let mut host_initial_mesh = DynamicMesh2d::default();
    host_initial_mesh.begin_write();
    host_initial_mesh.push_draw(nara_render_data::DynamicDraw2d::new(
        make_image_texture(),
        0,
        3,
    ));
    host_initial_mesh.extend_vertices(&[
        nara_render_data::DynamicVertex2d::default(),
        nara_render_data::DynamicVertex2d::default(),
        nara_render_data::DynamicVertex2d::default(),
    ]);
    host_initial_mesh.extend_indices(&[0, 1, 2]);
    host_initial_mesh.finish_write().unwrap();
    let initial_snapshot = host_initial_mesh.snapshot();

    let world = app.world_mut().unwrap();
    let owner = world.spawn((sim_a, pres_a)).id();
    let mask_entity = world
        .spawn((host_initial_mesh, BelugaMaskSource::new(owner, 0)))
        .id();

    // Update with dt = 0 so FixedUpdate does not tick; both sim_a and replacement sim_b have
    // matching (pose_revision = 1, asset_revision = 1).
    app.update_with_delta(Duration::ZERO).unwrap();
    let bounds_a = app
        .world()
        .get::<BelugaMaskSource>(mask_entity)
        .unwrap()
        .last_bounds()
        .unwrap();
    assert!((bounds_a[0] - (-10.0)).abs() < 1e-4 && (bounds_a[2] - 10.0).abs() < 1e-4);

    // Replace owner's BelugaSim with a fresh asset at the exact same (1, 1) revisions.
    let sim_b = BelugaSim::new(make_mask_asset(50.0));
    assert_eq!(sim_b.pose_revision(), 1);
    assert_eq!(sim_b.asset_revision(), 1);
    app.world_mut().unwrap().entity_mut(owner).insert(sim_b);
    app.update_with_delta(Duration::ZERO).unwrap();
    let bounds_b = app
        .world()
        .get::<BelugaMaskSource>(mask_entity)
        .unwrap()
        .last_bounds()
        .unwrap();
    assert!(
        (bounds_b[0] - 40.0).abs() < 1e-4 && (bounds_b[2] - 60.0).abs() < 1e-4,
        "expected BelugaMaskSource to refresh via publish_seq on matching (1,1) asset swap, got {bounds_b:?}"
    );

    // Removing BelugaMaskSource restores the previous host-authored mesh via on_discard.
    app.world_mut()
        .unwrap()
        .entity_mut(mask_entity)
        .remove::<BelugaMaskSource>();
    let restored = app
        .world()
        .get::<DynamicMesh2d>(mask_entity)
        .unwrap()
        .snapshot();
    assert!(Arc::ptr_eq(&restored, &initial_snapshot));

    // Re-attach BelugaMaskSource, sync once, then let the host overwrite DynamicMesh2d before
    // despawning the owner — the host's mesh must NOT be wiped!
    app.world_mut()
        .unwrap()
        .entity_mut(mask_entity)
        .insert(BelugaMaskSource::new(owner, 0));
    app.update_with_delta(Duration::ZERO).unwrap();

    let mut host_override = DynamicMesh2d::default();
    host_override.begin_write();
    host_override.push_draw(nara_render_data::DynamicDraw2d::new(
        make_image_texture(),
        0,
        3,
    ));
    host_override.extend_vertices(&[
        nara_render_data::DynamicVertex2d::default(),
        nara_render_data::DynamicVertex2d::default(),
        nara_render_data::DynamicVertex2d::default(),
    ]);
    host_override.extend_indices(&[0, 1, 2]);
    host_override.finish_write().unwrap();
    let override_snapshot = host_override.snapshot();

    app.world_mut()
        .unwrap()
        .entity_mut(mask_entity)
        .insert(host_override);
    app.world_mut().unwrap().despawn(owner);
    app.update_with_delta(Duration::ZERO).unwrap();

    let after_despawn = app
        .world()
        .get::<DynamicMesh2d>(mask_entity)
        .unwrap()
        .snapshot();
    assert!(
        Arc::ptr_eq(&after_despawn, &override_snapshot),
        "owner despawn must not wipe a host-overwritten DynamicMesh2d"
    );
}
