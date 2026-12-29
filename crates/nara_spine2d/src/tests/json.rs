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
                SpineError::Runtime(spine2d::Error::LimitExceeded { .. })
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
