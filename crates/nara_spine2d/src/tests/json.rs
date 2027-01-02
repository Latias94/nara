use super::*;
use nara_render_data::{AlphaEncoding2d, DynamicBlend2d};
use nara_scene_data::spatial::{GlobalTransform, Transform};
use spine2d::AnimationStateEvent::*;

const EXPORT: &str = r#"{
 "skeleton":{"spine":"4.3.00"},
 "bones":[{"name":"root"},{"name":"tip","parent":"root","x":6,"scaleX":2,"shearY":25}],
 "slots":[
  {"name":"mask","bone":"root","attachment":"clip"},
  {"name":"face","bone":"root","attachment":"ink","color":"8040ff80","dark":"204080"},
  {"name":"wing","bone":"tip","attachment":"glow","color":"8040ff80","dark":"204080","blend":"additive"},
  {"name":"mesh","bone":"root","attachment":"ink","blend":"multiply"},
  {"name":"weighted","bone":"root","attachment":"glow","blend":"screen"}],
 "skins":[{"name":"default","attachments":{
  "mask":{"clip":{"type":"clipping","end":"face","vertexCount":4,"vertices":[0,-5,5,-5,5,5,0,5]}},
  "face":{"ink":{"width":8,"height":8}},
  "wing":{"glow":{"width":2,"height":2}},
  "mesh":{"ink":{"type":"mesh","uvs":[0,0,1,0,0,1],"triangles":[0,1,2],"vertices":[0,0,4,0,0,4]}},
  "weighted":{"glow":{"type":"mesh","uvs":[0,0,1,0,0,1],"triangles":[0,1,2],"vertices":[2,0,0,0,0.5,1,0,0,0.5,1,0,4,0,1,1,0,0,4,1]}}
 }}],
 "events":{"hit":{"int":3}},
 "animations":{"strike":{
  "bones":{"tip":{"translate":[{}, {"time":1,"x":8}]}},
  "events":[{"time":0.25,"name":"hit"}]
 }}
}"#;
fn player() -> SpinePlayer {
    SpinePlayer::new(
        SpineAsset::from_json(EXPORT, ATLAS, LoadLimits::default(), |_| Some(texture())).unwrap(),
        SimClock::Fixed,
    )
}
#[test]
fn every_step_publishes_rebound_pages_and_new_geometry_without_a_fixed_tick() {
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    let id = app
        .world_mut()
        .unwrap()
        .spawn(player().with_source_handle(handle))
        .id();
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let tick = app.world().resource::<FixedTime>().tick();
    let initial = app.world().get::<DynamicMesh2d>(id).unwrap().snapshot();
    assert_eq!(initial.revision, 1);
    let changed = EXPORT.replace(r#""x":6"#, r#""x":12"#);
    for (json, reload) in [(EXPORT, false), (changed.as_str(), true)] {
        let asset =
            SpineAsset::from_json(json, ATLAS, LoadLimits::default(), |_| Some(texture())).unwrap();
        let expected = asset
            .page(asset.atlas().id(), 0)
            .unwrap()
            .textures
            .texture
            .clone();
        app.world_mut()
            .unwrap()
            .resource_mut::<nara_asset::Assets<SpineAsset>>()
            .insert(handle, asset);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().resource::<FixedTime>().tick(), tick);
        let mesh = app.world().get::<DynamicMesh2d>(id).unwrap();
        assert_eq!(mesh.draws[0].texture, expected);
        assert_eq!(mesh.vertices != initial.vertices, reload);
        let player = app.world().get::<SpinePlayer>(id).unwrap();
        assert_eq!(player.pose_revision(), 1 + u64::from(reload));
        assert_eq!(player.published_mesh_revision(), player.pose_revision());
    }
}

#[test]
fn budgets_precede_page_resolution() {
    for i in 0..7 {
        let mut l = LoadLimits::default();
        match i {
            0 => l.max_json_bytes = EXPORT.len() - 1,
            1 => l.max_atlas_bytes = ATLAS.len() - 1,
            2 => l.runtime.max_bones = 1,
            3 => l.runtime.max_slots = 4,
            4 => l.max_attachments = 4,
            5 => l.runtime.max_atlas_pages = 1,
            _ => l.runtime.max_decoded_bytes = 1,
        }
        let err = SpineAsset::from_json(EXPORT, ATLAS, l, |_| panic!("over budget")).unwrap_err();
        assert!(
            matches!(
                err,
                SpineAssetError::Runtime(spine2d::Error::LimitExceeded { .. })
            ),
            "{i}: {err}"
        );
    }
}
#[test]
fn synchronous_and_timeline_dispatch_survive_a_bad_command() {
    let mut p = player();
    p.set_animation(0, "strike", false);
    p.set_animation(0, "unknown", false);
    p.clear_track(0);
    p.add_animation(1, "strike", false, 0.);
    let mut log = vec![];
    assert!(p.step(0.5, |e| log.push(e)).is_err());
    assert_eq!(log.len(), 1);
    p.step(0.5, |e| log.push(e)).unwrap();
    p.step(0.5, |e| log.push(e)).unwrap();
    p.set_empty_animation(1, 0.1);
    p.step(0., |e| log.push(e)).unwrap();
    let events: Vec<_> = log.iter().map(|e| (e.track_index, &e.event)).collect();
    assert!(
        matches!(events.as_slice(), [
            (0, Start), (0, End), (0, Dispose), (1, Start),
            (1, Event(hit)), (1, Complete), (1, Interrupt), (1, Start), (1, Complete)
        ] if hit.int_value() == 3 && hit.data().name() == "hit"),
        "{events:?}"
    );
    assert_eq!(log[2].animation_name(), "strike");
    // The zero-duration empty entry completes on its first apply, even at dt=0.
    assert_ne!(log[5].entry, log[8].entry);
    assert_eq!(log[7].entry, log[8].entry);
}

#[test]
fn delays_reject_nonfinite_values_and_preserve_auto_chaining() {
    for empty in [false, true] {
        let add = |delay| {
            if empty {
                SpineCommand::AddEmpty {
                    track: 0,
                    mix: 0.125,
                    delay,
                }
            } else {
                SpineCommand::Add {
                    track: 0,
                    animation: "strike".into(),
                    looped: false,
                    delay,
                }
            }
        };
        for delay in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
            let mut p = player();
            p.set_animation(0, "strike", false);
            p.queue(add(delay));
            p.queue(add(-0.25));
            let mut log = Vec::new();
            assert!(matches!(p.step(0., |e| log.push(e.event)),
                Err(SpineError::InvalidDelay(d)) if d.to_bits() == delay.to_bits()));
            assert!(matches!(log.as_slice(), [Start]));
            let first = p.state().track(0).unwrap();
            assert!(first.next(p.state()).is_none());
            p.step(0., |e| log.push(e.event)).unwrap();
            let next = first.next(p.state()).unwrap();
            near(
                next.entry(p.state()).unwrap().delay(),
                if empty { 0.625 } else { 0.75 },
            );
            p.step(0.8, |_| {}).unwrap();
            p.step(0.01, |_| {}).unwrap();
            assert_eq!(p.state().track(0), Some(next));
        }
    }
}

#[test]
fn removing_player_restores_only_its_own_publication() {
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let auto = world.spawn(player()).id();
    let mut host = DynamicMesh2d::default();
    SpineRenderScratch::default()
        .sync(&player(), &mut host)
        .unwrap();
    let original = host.snapshot();
    let explicit = world.spawn((player(), host.clone())).id();
    let replaced = world.spawn(player()).id();
    app.update_with_delta(Duration::from_millis(40)).unwrap();
    let world = app.world_mut().unwrap();
    assert!(!world.get::<DynamicMesh2d>(auto).unwrap().draws.is_empty());
    assert!(!Arc::ptr_eq(
        &world.get::<DynamicMesh2d>(explicit).unwrap().snapshot(),
        &original
    ));
    world.entity_mut(replaced).insert(host);
    for id in [auto, explicit, replaced] {
        world.entity_mut(id).remove::<SpinePlayer>();
    }
    let cleared = world.get::<DynamicMesh2d>(auto).unwrap();
    assert!(cleared.draws.is_empty() && cleared.vertices.is_empty() && cleared.bounds.is_none());
    for id in [explicit, replaced] {
        assert!(Arc::ptr_eq(
            &world.get::<DynamicMesh2d>(id).unwrap().snapshot(),
            &original
        ));
    }
}

#[test]
fn missing_mesh_keeps_simulating_and_recovers_on_reinsertion() {
    use nara_ecs::Messages;
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let mut p = player();
    p.clock = SimClock::Virtual;
    let socket = SpineBoneSocket2d::new(p.asset(), "tip").unwrap();
    let id = app.world_mut().unwrap().spawn(p).id();
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(id).remove::<DynamicMesh2d>();
    world
        .get_mut::<SpinePlayer>(id)
        .unwrap()
        .set_animation(0, "strike", false);
    let mut events = world.resource::<Messages<SpineEvent>>().get_cursor();
    let mut errors = world.resource::<Messages<SpineFailure>>().get_cursor();
    let mut log = Vec::new();
    for _ in 0..3 {
        app.update_with_delta(Duration::from_millis(100)).unwrap();
        let world = app.world();
        log.extend(
            events
                .read(world.resource())
                .map(|e| e.record.event.clone()),
        );
        let frame_errors: Vec<_> = errors.read(world.resource()).collect();
        assert_eq!(frame_errors.len(), 1);
        assert_eq!(frame_errors[0].entity, id);
        assert!(matches!(frame_errors[0].error, SpineError::MissingMesh));
    }
    assert!(matches!(log.as_slice(), [Start, Event(hit)] if hit.data().name() == "hit"));
    let p = app.world().get::<SpinePlayer>(id).unwrap();
    near(p.skeleton().time(), 0.31);
    near(socket.local(p).unwrap().translation.x, 8.4);
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .insert(DynamicMesh2d::default());
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert_eq!(errors.read(app.world().resource()).count(), 0);
    let mut expected = DynamicMesh2d::default();
    let p = app.world().get::<SpinePlayer>(id).unwrap();
    near(socket.local(p).unwrap().translation.x, 9.2);
    SpineRenderScratch::default()
        .sync(p, &mut expected)
        .unwrap();
    assert_eq!(
        app.world().get::<DynamicMesh2d>(id).unwrap().snapshot(),
        expected.snapshot()
    );
}

#[test]
fn ecs_reports_failure_and_dispatches_queued_transition_on_update() {
    use nara_ecs::Messages;
    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let mut p = player();
    p.clock = SimClock::Virtual;
    p.set_empty_animation(0, -1.);
    p.set_animation(0, "strike", false);
    p.add_animation(0, "strike", false, 0.01);
    let id = app.world_mut().unwrap().spawn(p).id();
    let step = Duration::from_millis(20);
    app.update_with_delta(step).unwrap();
    let errors = app.world().resource::<Messages<SpineFailure>>();
    assert_eq!(errors.get_cursor().read(errors).next().unwrap().entity, id);
    let mut cursor = app.world().resource::<Messages<SpineEvent>>().get_cursor();
    let mut log = Vec::new();
    for _ in 0..2 {
        app.update_with_delta(step).unwrap();
        for message in cursor.read(app.world().resource::<Messages<SpineEvent>>()) {
            assert_eq!(message.entity, id);
            log.push(message.record.event.clone());
        }
    }
    assert!(
        matches!(log.as_slice(), [Start, Interrupt, Start]),
        "{log:?}"
    );
    assert_eq!(app.world().get::<DynamicMesh2d>(id).unwrap().revision, 2);
}

#[test]
fn normal_map_is_bound_only_to_its_page() {
    use nara_asset::{
        AssetSlot,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    };
    let normal = AssetSlot::inline(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![128, 128, 255, 255],
        )
        .unwrap(),
    );
    let asset = SpineAsset::from_json(EXPORT, ATLAS, LoadLimits::default(), |page| {
        let mut binding = texture();
        if page.index == 1 {
            binding.normal = Some(normal.clone());
        }
        Some(binding)
    })
    .unwrap();
    let p = SpinePlayer::new(asset, SimClock::Virtual);
    let mut mesh = DynamicMesh2d::default();
    SpineRenderScratch::default().sync(&p, &mut mesh).unwrap();
    assert_eq!(mesh.draws.len(), 4);
    for (i, d) in mesh.draws.iter().enumerate() {
        let lit = i % 2 == 1;
        assert_eq!(d.lit, lit);
        assert_eq!(d.normal_texture.as_ref(), lit.then_some(&normal));
        assert_eq!(d.normal_uv_bounds, [0., 0., 1., 1.]);
    }
}
#[test]
fn socket_includes_shear_parent_transform_and_flip() {
    let mut p = player();
    let socket = SpineBoneSocket2d::new(p.asset(), "tip").unwrap();
    assert!(socket.local(&player()).is_none());
    p.set_animation(0, "strike", false);
    p.skeleton_mut().set_scale_x(-1.);
    p.step(0.5, |_| {}).unwrap();
    let local = socket.local(&p).unwrap();
    assert!(local.has_shear && local.non_uniform_scale && !local.singular);
    near(local.translation.x, -10.);
    let parent = GlobalTransform::from_transform(Transform::from_xy(30., 6.));
    let world = socket.world(&p, &parent).unwrap();
    near(world.affine.transform_point2(Vec2::X).x, 18.);
    near(world.translation.y, 6.);
}
#[test]
fn clipped_mesh_blends_tints_and_atomic_publication() {
    let mut p = player();
    let mut scratch = SpineRenderScratch::default();
    let mut mesh = DynamicMesh2d::default();
    p.set_animation(0, "strike", false);
    p.step(0.5, |_| {}).unwrap();
    scratch.sync(&p, &mut mesh).unwrap();
    let saved = mesh.snapshot();
    use DynamicBlend2d::*;
    assert_eq!(
        mesh.draws.iter().map(|d| d.blend).collect::<Vec<_>>(),
        [Normal, Additive, Multiply, Screen]
    );
    for (i, d) in mesh.draws.iter().enumerate() {
        let page = p.asset().page(p.asset().atlas().id(), i % 2).unwrap();
        assert_eq!(d.texture, page.textures.texture);
        assert_eq!(
            d.alpha_encoding,
            [AlphaEncoding2d::Straight, AlphaEncoding2d::Premultiplied][i % 2]
        );
        assert_eq!(d.two_color, i < 2);
        let indices = &mesh.indices[d.first_index as usize..][..d.index_count as usize];
        let first = mesh.vertices[indices[0] as usize];
        if i == 0 {
            assert!(
                indices
                    .iter()
                    .all(|&j| mesh.vertices[j as usize].position[0] >= -1e-5)
            );
        }
        if i == 3 {
            near(first.position[0], 5.);
        }
        if i < 2 {
            near(first.color[0], 0.2158605);
            near(first.color[3], 128. / 255.);
            near(first.dark_color[1], 0.05126946);
            near(first.dark_color[3], i as f32);
        }
    }
    p.skeleton_mut().set_color([f32::NAN, 1., 1., 1.]);
    assert!(matches!(
        scratch.sync(&p, &mut mesh),
        Err(SpineError::Mesh(_))
    ));
    assert!(Arc::ptr_eq(&mesh.snapshot(), &saved));
    p.skeleton_mut().set_color([1.; 4]);
    p.skeleton_mut().set_scale_x(-1.);
    p.step(0., |_| {}).unwrap();
    scratch.sync(&p, &mut mesh).unwrap();
    assert_eq!(mesh.revision, saved.revision + 1);
    near(mesh.bounds.unwrap().min.x, -saved.bounds.unwrap().max.x);
}

#[test]
fn time_scale_validates_and_scales_animation_and_skeleton_clock() {
    let mut p = player();
    assert_eq!(p.time_scale(), 1.0);
    for bad in [-0.1, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(matches!(
            p.set_time_scale(bad),
            Err(SpineError::InvalidTimeScale(s)) if s.to_bits() == bad.to_bits()
        ));
    }
    assert_eq!(p.time_scale(), 1.0);

    p.set_animation(0, "strike", false);
    p.set_time_scale(0.0).unwrap();
    let mut events = Vec::new();
    p.step(0.5, |e| events.push(e.event)).unwrap();
    assert!(matches!(events.as_slice(), [Start]));
    near(p.skeleton().time(), 0.0);
    near(p.skeleton().bones()[1].world_x(), 6.0);

    p.set_time_scale(0.5).unwrap();
    events.clear();
    p.step(0.6, |e| events.push(e.event)).unwrap();
    near(p.skeleton().time(), 0.3);
    near(p.skeleton().bones()[1].world_x(), 8.4);
    assert!(matches!(events.as_slice(), [Event(hit)] if hit.data().name() == "hit"));

    p.set_time_scale(f32::MAX).unwrap();
    assert!(matches!(
        p.step(2.0, |_| {}),
        Err(SpineError::InvalidDelta(_))
    ));
    near(p.skeleton().time(), 0.3);
}

#[test]
fn batched_set_clear_set_preserves_fifo_event_order_without_mutex() {
    let mut p = player();
    p.set_animation(0, "strike", false);
    p.clear_track(0);
    p.set_animation(0, "strike", true);
    let mut log = Vec::new();
    p.step(0.0, |e| log.push(e)).unwrap();
    let events: Vec<_> = log.iter().map(|e| (e.track_index, &e.event)).collect();
    assert!(
        matches!(
            events.as_slice(),
            [(0, Start), (0, End), (0, Dispose), (0, Start)]
        ),
        "{events:?}"
    );
    assert_eq!(log[0].entry, log[1].entry);
    assert_eq!(log[1].entry, log[2].entry);
    assert_ne!(log[0].entry, log[3].entry);
    assert_eq!(log[2].animation_name(), "strike");
}

#[cfg(feature = "binary")]
#[test]
fn cook_json_to_skel_round_trips_poses_events_and_meshes() {
    use spine2d::SkelEncodeOptions;

    let compact =
        SpineAsset::cook_json_to_skel(EXPORT, LoadLimits::default(), SkelEncodeOptions::compact())
            .unwrap();
    let full =
        SpineAsset::cook_json_to_skel(EXPORT, LoadLimits::default(), SkelEncodeOptions::default())
            .unwrap();
    assert!(compact.len() < EXPORT.len());
    assert!(compact.len() <= full.len());

    let too_small = LoadLimits {
        max_binary_bytes: compact.len() - 1,
        ..Default::default()
    };
    assert!(matches!(
        SpineAsset::cook_json_to_skel(EXPORT, too_small, SkelEncodeOptions::compact()),
        Err(SpineAssetError::Runtime(
            spine2d::Error::LimitExceeded { .. }
        ))
    ));

    let json_asset =
        SpineAsset::from_json(EXPORT, ATLAS, LoadLimits::default(), |_| Some(texture())).unwrap();
    let encoded_from_asset = json_asset
        .to_skel_bytes(SkelEncodeOptions::compact())
        .unwrap();
    assert_eq!(encoded_from_asset, compact);

    let bin_asset =
        SpineAsset::from_binary(&compact, ATLAS, LoadLimits::default(), |_| Some(texture()))
            .unwrap();
    let mut json_player = SpinePlayer::new(json_asset, SimClock::Fixed);
    let mut bin_player = SpinePlayer::new(bin_asset, SimClock::Fixed);
    json_player.set_animation(0, "strike", false);
    bin_player.set_animation(0, "strike", false);

    let mut json_events = Vec::new();
    let mut bin_events = Vec::new();
    let mut json_mesh = DynamicMesh2d::default();
    let mut bin_mesh = DynamicMesh2d::default();
    let mut scratch = SpineRenderScratch::default();

    for _ in 0..4 {
        json_player.step(0.25, |e| json_events.push(e)).unwrap();
        bin_player.step(0.25, |e| bin_events.push(e)).unwrap();
        for (jb, bb) in json_player
            .skeleton()
            .bones()
            .iter()
            .zip(bin_player.skeleton().bones().iter())
        {
            near(jb.world_x(), bb.world_x());
            near(jb.world_y(), bb.world_y());
        }
        scratch.sync(&json_player, &mut json_mesh).unwrap();
        scratch.sync(&bin_player, &mut bin_mesh).unwrap();
        assert_eq!(json_mesh.draws.len(), bin_mesh.draws.len());
        assert_eq!(json_mesh.indices, bin_mesh.indices);
        assert_eq!(json_mesh.vertices.len(), bin_mesh.vertices.len());
        for (jv, bv) in json_mesh.vertices.iter().zip(bin_mesh.vertices.iter()) {
            for k in 0..2 {
                near(jv.position[k], bv.position[k]);
                near(jv.uv[k], bv.uv[k]);
            }
            for k in 0..4 {
                near(jv.color[k], bv.color[k]);
                near(jv.dark_color[k], bv.dark_color[k]);
            }
        }
    }
    let names = |log: &[spine2d::AnimationEventRecord]| {
        log.iter()
            .map(|e| {
                (
                    e.track_index,
                    e.animation_name().to_owned(),
                    format!("{:?}", e.event),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&json_events), names(&bin_events));
}

#[test]
fn paused_virtual_player_avoids_mesh_churn_and_republishes_on_mutation_or_swap() {
    use nara_ecs::Messages;

    let mut app = App::new();
    app.add_plugins(Spine2dPlugin).unwrap();
    let mut p = player();
    p.clock = SimClock::Virtual;
    p.set_animation(0, "strike", false);
    let id = app.world_mut().unwrap().spawn(p).id();

    // Advance one active frame so the player publishes an initial animated pose.
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    // Pause virtual time via global time_scale = 0.0 so CoreStage::Update still runs every frame
    // while VirtualTime::delta_seconds() == 0.0.
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.0)
        .unwrap();

    let baseline_mesh = app.world().get::<DynamicMesh2d>(id).unwrap().snapshot();
    let baseline_player = app.world().get::<SpinePlayer>(id).unwrap();
    let baseline_pose_rev = baseline_player.pose_revision();
    let baseline_pub_rev = baseline_player.published_mesh_revision();
    assert_eq!(baseline_pose_rev, 1);
    assert_eq!(baseline_pub_rev, 1);
    assert_eq!(baseline_mesh.revision, 1);

    // 5 paused frames (both wall-clock frames with virtual time_scale = 0 and Duration::ZERO)
    // must not step, re-render, re-allocate, or bump any revision.
    for delta in [
        Duration::from_millis(16),
        Duration::from_millis(16),
        Duration::from_millis(16),
        Duration::from_millis(16),
        Duration::ZERO,
    ] {
        app.update_with_delta(delta).unwrap();
        assert_eq!(
            app.world()
                .resource::<nara_app::VirtualTime>()
                .delta_seconds(),
            0.0
        );
        let mesh = app.world().get::<DynamicMesh2d>(id).unwrap();
        let player = app.world().get::<SpinePlayer>(id).unwrap();
        assert_eq!(player.pose_revision(), baseline_pose_rev);
        assert_eq!(player.published_mesh_revision(), baseline_pub_rev);
        assert_eq!(mesh.revision, baseline_mesh.revision);
        assert!(Arc::ptr_eq(&mesh.snapshot(), &baseline_mesh));
    }

    // Mutating the skeleton while paused triggers exactly one update, then zero churn.
    app.world_mut()
        .unwrap()
        .get_mut::<SpinePlayer>(id)
        .unwrap()
        .skeleton_mut()
        .set_scale_x(-1.0);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let mutated_mesh = app.world().get::<DynamicMesh2d>(id).unwrap().snapshot();
    assert_eq!(mutated_mesh.revision, baseline_mesh.revision + 1);
    assert!(!Arc::ptr_eq(&mutated_mesh, &baseline_mesh));
    near(
        mutated_mesh.bounds.unwrap().min.x,
        -baseline_mesh.bounds.unwrap().max.x,
    );
    let mutated_pose_rev = app.world().get::<SpinePlayer>(id).unwrap().pose_revision();
    for _ in 0..3 {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        let mesh = app.world().get::<DynamicMesh2d>(id).unwrap();
        let player = app.world().get::<SpinePlayer>(id).unwrap();
        assert_eq!(player.pose_revision(), mutated_pose_rev);
        assert_eq!(mesh.revision, mutated_mesh.revision);
        assert!(Arc::ptr_eq(&mesh.snapshot(), &mutated_mesh));
    }

    // Queuing a command while paused applies it once, emits Start, then stops churning.
    let mut events = app.world().resource::<Messages<SpineEvent>>().get_cursor();
    let _ = events
        .read(app.world().resource::<Messages<SpineEvent>>())
        .count();
    app.world_mut()
        .unwrap()
        .get_mut::<SpinePlayer>(id)
        .unwrap()
        .set_animation(0, "strike", true);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let queued_events: Vec<_> = events
        .read(app.world().resource::<Messages<SpineEvent>>())
        .map(|e| e.record.event.clone())
        .collect();
    assert!(queued_events.iter().any(|e| matches!(e, Start)));
    let queued_mesh = app.world().get::<DynamicMesh2d>(id).unwrap().snapshot();
    assert_eq!(queued_mesh.revision, mutated_mesh.revision + 1);
    let queued_pose_rev = app.world().get::<SpinePlayer>(id).unwrap().pose_revision();
    for _ in 0..3 {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        let mesh = app.world().get::<DynamicMesh2d>(id).unwrap();
        let player = app.world().get::<SpinePlayer>(id).unwrap();
        assert_eq!(player.pose_revision(), queued_pose_rev);
        assert_eq!(mesh.revision, queued_mesh.revision);
        assert!(Arc::ptr_eq(&mesh.snapshot(), &queued_mesh));
    }

    // Swapping DynamicMesh2d while paused immediately republishes into the new component,
    // then resumes zero churn.
    let fresh_mesh = DynamicMesh2d::default();
    let fresh_snapshot = fresh_mesh.snapshot();
    app.world_mut().unwrap().entity_mut(id).insert(fresh_mesh);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let swapped_mesh = app.world().get::<DynamicMesh2d>(id).unwrap().snapshot();
    assert!(!Arc::ptr_eq(&swapped_mesh, &fresh_snapshot));
    assert!(!swapped_mesh.draws.is_empty());
    assert_eq!(swapped_mesh.revision, 1);
    let swapped_pose_rev = app.world().get::<SpinePlayer>(id).unwrap().pose_revision();
    for _ in 0..3 {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        let mesh = app.world().get::<DynamicMesh2d>(id).unwrap();
        let player = app.world().get::<SpinePlayer>(id).unwrap();
        assert_eq!(player.pose_revision(), swapped_pose_rev);
        assert_eq!(mesh.revision, swapped_mesh.revision);
        assert!(Arc::ptr_eq(&mesh.snapshot(), &swapped_mesh));
    }

    // Removing DynamicMesh2d while paused reports MissingMesh; reinserting recovers once.
    let mut failures = app
        .world()
        .resource::<Messages<SpineFailure>>()
        .get_cursor();
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .remove::<DynamicMesh2d>();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let missing: Vec<_> = failures
        .read(app.world().resource::<Messages<SpineFailure>>())
        .collect();
    assert_eq!(missing.len(), 1);
    assert!(matches!(missing[0].error, SpineError::MissingMesh));

    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .insert(DynamicMesh2d::default());
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        failures
            .read(app.world().resource::<Messages<SpineFailure>>())
            .count(),
        0
    );
    let recovered = app.world().get::<DynamicMesh2d>(id).unwrap().snapshot();
    assert!(!recovered.draws.is_empty());
    for _ in 0..3 {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(Arc::ptr_eq(
            &app.world().get::<DynamicMesh2d>(id).unwrap().snapshot(),
            &recovered
        ));
    }
}

#[test]
fn zero_time_scale_applies_queued_commands_once_then_avoids_churn() {
    use nara_ecs::Messages;

    for (clock, mode) in [
        (SimClock::Virtual, SpinePublishMode::EveryStep),
        (SimClock::Fixed, SpinePublishMode::EveryStep),
        (SimClock::Fixed, SpinePublishMode::Coalesced),
    ] {
        let mut app = App::new();
        app.add_plugins(Spine2dPlugin).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<FixedTime>()
            .set_timestep(Duration::from_millis(10))
            .unwrap();

        let mut p = player().with_publish_mode(mode);
        p.clock = clock;
        p.set_time_scale(0.0).unwrap();
        p.set_animation(0, "strike", false);
        let id = app.world_mut().unwrap().spawn(p).id();

        let mut events = app.world().resource::<Messages<SpineEvent>>().get_cursor();

        // First frame (with 2 fixed steps on Fixed clock) applies queued commands and publishes.
        app.update_with_delta(Duration::from_millis(20)).unwrap();
        let initial_events: Vec<_> = events
            .read(app.world().resource::<Messages<SpineEvent>>())
            .map(|e| e.record.event.clone())
            .collect();
        assert!(matches!(initial_events.as_slice(), [Start]));
        let settled_mesh = app.world().get::<DynamicMesh2d>(id).unwrap().snapshot();
        assert!(!settled_mesh.draws.is_empty());
        assert_eq!(settled_mesh.revision, 1);
        let settled_player = app.world().get::<SpinePlayer>(id).unwrap();
        let settled_pose_rev = settled_player.pose_revision();
        assert_eq!(settled_player.published_mesh_revision(), settled_pose_rev);
        near(settled_player.skeleton().time(), 0.0);

        // Next 5 frames with time_scale == 0.0 must produce zero mesh/revision churn.
        for _ in 0..5 {
            app.update_with_delta(Duration::from_millis(20)).unwrap();
            let mesh = app.world().get::<DynamicMesh2d>(id).unwrap();
            let player = app.world().get::<SpinePlayer>(id).unwrap();
            assert_eq!(player.pose_revision(), settled_pose_rev);
            assert_eq!(player.published_mesh_revision(), settled_pose_rev);
            assert_eq!(mesh.revision, settled_mesh.revision);
            assert!(Arc::ptr_eq(&mesh.snapshot(), &settled_mesh));
            assert_eq!(
                events
                    .read(app.world().resource::<Messages<SpineEvent>>())
                    .count(),
                0
            );
        }

        // Restoring a positive time scale immediately resumes stepping and mesh publication.
        app.world_mut()
            .unwrap()
            .get_mut::<SpinePlayer>(id)
            .unwrap()
            .set_time_scale(1.0)
            .unwrap();
        app.update_with_delta(Duration::from_millis(20)).unwrap();
        let resumed_mesh = app.world().get::<DynamicMesh2d>(id).unwrap().snapshot();
        assert!(!Arc::ptr_eq(&resumed_mesh, &settled_mesh));
        assert!(resumed_mesh.revision > settled_mesh.revision);
        near(
            app.world()
                .get::<SpinePlayer>(id)
                .unwrap()
                .skeleton()
                .time(),
            0.02,
        );
    }
}
