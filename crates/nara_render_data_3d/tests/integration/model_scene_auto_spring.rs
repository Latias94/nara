use std::{sync::Arc, time::Duration};

use nara_animation::{
    AutoSpringBindError, HitStopRequest, LocalWindKind, LocalWindVolume3d, ModelInstance3d,
    PosePostProcessPlugin, SpringBone3d, SpringCollider3d, TimeScaleBank, TimeScaleChannel,
};
use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, Assets, Handle, NpakEntryKind, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    load_asset_product_sync,
    model::{
        CharacterRigAsset, CharacterRigSpecVersion, CharacterSkeletonBone, MeshAsset,
        MeshAttributes, ModelAsset, ModelNode, ModelPrimitive, ModelSkin, SkeletonAsset,
        SkeletonJoint, SpringBoneRig, SpringChain, SpringJoint, VertexSkin,
    },
};
use nara_core::{Affine3A, AssetId, EntityUuid, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_data_3d::model_scene::{
    ModelAutoSpring3d, ModelAutoSpringState3d, ModelCharacterRig3d, ModelScene3d,
    ModelScene3dPlugin, ModelSceneError, ModelSceneFailure,
};
use nara_scene::{
    WorldWind3d,
    spatial::{ChildOf, SpatialPlugin, Transform},
};

fn fixture() -> (App, Handle<ModelAsset>, Handle<ModelAsset>) {
    let source: AssetId = "0193f601-2200-7000-8000-000000000001".parse().unwrap();
    let model_ref = AssetProductRef::primary(source);
    let named = |name| AssetProductRef::named(source, name).unwrap();
    let mesh = named("mesh:body");
    let skeleton = named("skeleton:body");
    let rig = named("character_rig:default");
    let vrm = named("model:vrm");
    let down = -Vec3::Y * 0.3;
    let bones = [
        ("hips", None, Vec3::Y),
        ("spine", Some(0), -down),
        ("chest", Some(1), -down),
        ("thigh_l", Some(0), -Vec3::X * 0.15),
        ("calf_l", Some(3), down),
        ("thigh_r", Some(0), Vec3::X * 0.15),
        ("calf_r", Some(5), down),
        ("cape_0", Some(2), Vec3::Z * 0.5),
        ("cape_1", Some(7), down),
        ("cape_2", Some(8), down),
        ("banner_0", Some(2), Vec3::X),
        ("banner_1", Some(10), down),
        ("ribbon_single", Some(2), Vec3::Z),
    ];
    let mut nodes: Vec<_> = bones
        .iter()
        .enumerate()
        .map(|(i, &(name, parent, offset))| ModelNode {
            id: EntityUuid::try_from_bytes([i as u8 + 1; 16]).unwrap(),
            name: name.into(),
            parent,
            local_transform: Affine3A::from_translation(offset),
            primitives: vec![],
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        })
        .collect();
    // Both draws share a single palette. Binding per primitive would double the forces.
    nodes[0].primitives = vec![
        ModelPrimitive {
            mesh,
            material: None
        };
        2
    ];
    nodes[0].skin = Some(ModelSkin {
        skeleton,
        joints: (0..nodes.len() as u32).collect(),
    });
    let joints = nodes
        .iter()
        .map(|node| SkeletonJoint {
            name: node.name.clone(),
            parent: node.parent,
            local_transform: node.local_transform,
            inverse_bind: Affine3A::IDENTITY,
        })
        .collect();
    let explicit = CharacterRigAsset {
        spec_version: CharacterRigSpecVersion::Vrm1,
        skeleton: nodes
            .iter()
            .enumerate()
            .map(|(i, node)| CharacterSkeletonBone {
                bone_index: i as u16,
                node_index: i as u32,
                entity_id: node.id,
                name: node.name.clone(),
                parent_bone: node.parent.map(|p| p as u16),
            })
            .collect(),
        humanoid_bones: Default::default(),
        spring_bone: Some(SpringBoneRig {
            spec_version: "1.0".into(),
            colliders: vec![],
            collider_groups: vec![],
            springs: vec![SpringChain {
                name: Some("authored cape".into()),
                center_bone: None,
                collider_groups: vec![],
                joints: [7, 8, 9]
                    .map(|bone| SpringJoint {
                        bone,
                        hit_radius: 0.02,
                        stiffness: 1.,
                        gravity_power: 0.,
                        gravity_dir: [0., -1., 0.],
                        drag_force: 0.3,
                    })
                    .into(),
            }],
        }),
        node_constraints: vec![],
        look_at: None,
        expressions: None,
    };
    let model = ModelAsset::new(nodes).unwrap();
    let character = model.clone().with_character_rig(rig).unwrap();
    let triangle = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [7, 8, 10, 11],
                    weights: [0.25; 4]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let products = [
        (
            model_ref,
            NpakEntryKind::Model,
            model.encode_cooked().unwrap(),
        ),
        (
            vrm,
            NpakEntryKind::Model,
            character.encode_cooked().unwrap(),
        ),
        (
            rig,
            NpakEntryKind::CharacterRig,
            explicit.encode_cooked().unwrap(),
        ),
        (mesh, NpakEntryKind::Mesh, triangle.encode_cooked().unwrap()),
        (
            skeleton,
            NpakEntryKind::Skeleton,
            SkeletonAsset::new(joints).unwrap().encode_cooked().unwrap(),
        ),
    ];
    let inputs = products
        .each_ref()
        .map(|(id, kind, bytes)| NpakInput::for_product(*id, *kind, bytes, NpakCompression::None));
    let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        ModelScene3dPlugin,
        PosePostProcessPlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    let world = app.world_mut().unwrap();
    let model = load_asset_product_sync(world, model_ref).unwrap();
    let vrm = load_asset_product_sync(world, vrm).unwrap();
    load_asset_product_sync::<MeshAsset>(world, mesh).unwrap();
    load_asset_product_sync::<SkeletonAsset>(world, skeleton).unwrap();
    load_asset_product_sync::<CharacterRigAsset>(world, rig).unwrap();
    (app, model, vrm)
}

fn reload<T: nara_asset::Asset>(world: &mut World, handle: Handle<T>, value: T) {
    let mut batch = nara_asset::AssetBatch::default();
    batch.stage(handle, Some(value));
    batch.commit(world).unwrap();
}

fn bindings(world: &mut World, chains: usize, colliders: usize) -> Vec<Entity> {
    let mut ids: Vec<_> = world
        .query::<(Entity, &SpringBone3d)>()
        .iter(world)
        .map(|(e, _)| e)
        .collect();
    assert_eq!(ids.len(), chains);
    ids.extend(
        world
            .query::<(Entity, &SpringCollider3d)>()
            .iter(world)
            .map(|(e, _)| e),
    );
    assert_eq!(ids.len(), chains + colliders);
    ids
}

fn retired(world: &World, old: &[Entity]) {
    for &entity in old {
        assert!(world.get_entity(entity).is_err(), "leaked {entity:?}");
    }
}

// Reuse the cooked hierarchy, but vary which products and joint subsets each draw binds.
fn palette_model(
    world: &mut World,
    model: Handle<ModelAsset>,
    copies: usize,
    palettes: &[(&[u32], &str)],
) -> Entity {
    let source = AssetId::try_from_bytes([88; 16]).unwrap();
    let mesh = AssetProductRef::named(source, "modular").unwrap();
    let triangle = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0, 1, 0, 0],
                    weights: [0.5, 0.5, 0., 0.]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    nara_asset::add_asset_product(world, mesh, triangle).unwrap();
    let mut template = world
        .resource::<Assets<ModelAsset>>()
        .get(model)
        .unwrap()
        .nodes()
        .to_vec();
    template[0].skin = None;
    template[0].primitives.clear();
    let mut nodes = Vec::new();
    for _ in 0..copies {
        let offset = nodes.len() as u32;
        for mut node in template.clone() {
            node.id = EntityUuid::try_from_bytes([nodes.len() as u8 + 1; 16]).unwrap();
            node.parent = node.parent.map(|p| p + offset);
            nodes.push(node);
        }
    }
    // Deliberately put the mesh hosts in the first tree even for the second armature.
    for (slot, &(indices, prefix)) in palettes.iter().enumerate() {
        let skeleton = AssetProductRef::named(source, &format!("skin:{slot}")).unwrap();
        let joints = indices
            .iter()
            .map(|&i| {
                let node = &nodes[i as usize];
                SkeletonJoint {
                    name: node.name.replace("cape_", prefix),
                    parent: node
                        .parent
                        .and_then(|p| indices.iter().position(|&j| j == p))
                        .map(|j| j as u32),
                    local_transform: node.local_transform,
                    inverse_bind: Affine3A::IDENTITY,
                }
            })
            .collect();
        nara_asset::add_asset_product(world, skeleton, SkeletonAsset::new(joints).unwrap())
            .unwrap();
        nodes[slot].primitives.push(ModelPrimitive {
            mesh,
            material: None,
        });
        nodes[slot].skin = Some(ModelSkin {
            skeleton,
            joints: indices.to_vec(),
        });
    }
    reload(world, model, ModelAsset::new(nodes).unwrap());
    let root = world.spawn(ModelAutoSpring3d::default()).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    root
}

#[test]
fn cloak_first_and_body_last_share_only_their_own_armatures_capsules() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let root = palette_model(
        world,
        model,
        2,
        &[
            (&[2, 7, 8, 9], "cape_"),
            // The second cloak has no shared joint with its body, just a shared ancestor.
            (&[20, 21, 22], "cape_"),
            (&[0, 1, 2, 3, 4, 5, 6], "cape_"),
            (&[13, 14, 15, 16, 17, 18, 19], "cape_"),
            (&[0, 1], "cape_"),
        ],
    );
    let ids = bindings(world, 2, 8);
    let instance = world.get::<ModelInstance3d>(root).unwrap();
    assert_eq!(instance.roots().len(), 2);
    let state = world.get::<ModelAutoSpringState3d>(root).unwrap();
    assert_eq!((state.bound_chains, state.bound_colliders), (2, 8));
    for offset in [0, 13] {
        let nodes = &instance.nodes()[offset..];
        let spring = ids[..2]
            .iter()
            .map(|&e| world.get::<SpringBone3d>(e).unwrap())
            .find(|s| s.joints[0].live_entity() == Some(nodes[7]))
            .unwrap();
        let parents: Vec<_> = spring
            .colliders
            .iter()
            .map(|p| {
                world
                    .get::<ChildOf>(p.live_entity().unwrap())
                    .unwrap()
                    .parent()
            })
            .collect();
        assert_eq!(parents, [nodes[0], nodes[1], nodes[3], nodes[5]]);
    }
}

#[test]
fn collider_free_armature_does_not_opt_into_world_contacts() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    palette_model(
        world,
        model,
        2,
        &[(&[0, 1], "cape_"), (&[15, 20, 21, 22], "cape_")],
    );
    let owner = bindings(world, 1, 1)[0];
    let spring = world.get::<SpringBone3d>(owner).unwrap();
    assert!(!spring.colliders.is_empty());
    assert!(
        spring
            .colliders
            .iter()
            .all(|p| p.resolve(world, owner).is_none())
    );
}

#[test]
fn identical_joint_slices_keep_distinct_skeleton_products_and_longest_chain_wins() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let root = palette_model(
        world,
        model,
        1,
        &[
            (&[7, 8], "cape_"),
            (&[7, 8, 9], "plain_"),
            (&[7, 8, 9], "banner_"),
            (&[7, 8, 9], "cape_"),
        ],
    );
    let owner = bindings(world, 1, 0)[0];
    let spring = world.get::<SpringBone3d>(owner).unwrap();
    let nodes = world.get::<ModelInstance3d>(root).unwrap().nodes();
    assert_eq!(
        spring.joints,
        [nodes[7].into(), nodes[8].into(), nodes[9].into()]
    );
    assert_eq!(
        spring.wind_sensitivity, 2.2,
        "first full-length draw wins ties"
    );
    assert_eq!(
        world
            .get::<ModelAutoSpringState3d>(root)
            .unwrap()
            .reports
            .len(),
        4
    );
}

#[test]
fn empty_vrm_spring_section_allows_fallback() {
    let (mut app, _, vrm) = fixture();
    let world = app.world_mut().unwrap();
    let (handle, rig) = world
        .resource::<Assets<CharacterRigAsset>>()
        .iter()
        .next()
        .unwrap();
    let mut empty = rig.clone();
    empty.spring_bone.as_mut().unwrap().springs.clear();
    reload(world, handle, empty);
    let root = world.spawn(ModelAutoSpring3d::default()).id();
    ModelScene3d::new(vrm).instantiate(world, root).unwrap();
    assert_eq!(
        world.get::<ModelCharacterRig3d>(root).unwrap().handle(),
        handle
    );
    bindings(world, 2, 4);
}

fn gust(direction: Vec3) -> LocalWindVolume3d {
    LocalWindVolume3d::new(
        LocalWindKind::DirectionalGust {
            direction,
            strength: 8.,
        },
        Vec3::ZERO,
        8.,
    )
}

fn directions(app: &App, root: Entity) -> [Vec3; 2] {
    let nodes = app.world().get::<ModelInstance3d>(root).unwrap().nodes();
    [7, 10].map(|i| app.world().get::<Transform>(nodes[i]).unwrap().rotation * Vec3::NEG_Y)
}

#[test]
fn channel_edits_and_removal_preserve_moving_solvers_and_their_frozen_pose() {
    use TimeScaleChannel::{Actor, Custom, Ui};
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let root = world.spawn((ModelAutoSpring3d::default(), Custom(1))).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let ids = bindings(world, 2, 4);
    let assert_channels = |world: &World, expected| {
        for &owner in &ids[..2] {
            assert!(world.get::<SpringBone3d>(owner).is_some());
            assert_eq!(world.get::<TimeScaleChannel>(owner).copied(), expected);
        }
        for &collider in &ids[2..] {
            assert!(world.get::<SpringCollider3d>(collider).is_some());
            assert!(world.get::<TimeScaleChannel>(collider).is_none());
        }
    };
    assert_channels(world, Some(Custom(1)));
    world.spawn(gust(Vec3::X));
    let dt = Duration::from_millis(17);
    for _ in 0..5 {
        app.update_with_delta(dt).unwrap();
    }
    let moving = directions(&app, root);
    assert!(moving.iter().all(|dir| dir.x > 0.001));
    for channel in [Some(Custom(1)), Some(Ui), None] {
        let world = app.world_mut().unwrap();
        if let Some(channel) = channel {
            world.entity_mut(root).insert(channel);
        } else {
            world.entity_mut(root).remove::<TimeScaleChannel>();
        }
        let mut bank = TimeScaleBank::default();
        assert!(bank.request(HitStopRequest {
            channel: channel.unwrap_or(Actor),
            entity: Some(root),
            scale: 0.,
            duration_secs: 1.,
            priority: 1
        }));
        world.insert_resource(bank);
        app.update_with_delta(dt).unwrap();
        assert_channels(app.world(), channel);
        for (held, before) in directions(&app, root).into_iter().zip(moving) {
            assert!(
                held.distance(before) < 1e-5,
                "{channel:?}: {before:?} -> {held:?}"
            );
        }
    }
    app.world_mut().unwrap().remove_resource::<TimeScaleBank>();
    app.update_with_delta(dt).unwrap();
    for (resumed, before) in directions(&app, root).into_iter().zip(moving) {
        assert!(resumed.x > before.x);
    }
}

#[test]
fn origin_exempt_model_only_responds_to_local_wind_in_its_domain() {
    use nara_scene::spatial::OriginExempt;
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let normal = world
        .spawn((ModelScene3d::new(model), ModelAutoSpring3d::default()))
        .id();
    let exempt = world
        .spawn((
            ModelScene3d::new(model),
            ModelAutoSpring3d::default(),
            OriginExempt,
        ))
        .id();
    world.spawn(gust(Vec3::X));
    world.spawn((gust(Vec3::Z), OriginExempt));
    for _ in 0..6 {
        app.update_with_delta(Duration::from_millis(17)).unwrap();
    }
    for dir in directions(&app, normal) {
        assert!(dir.x > 0.001 && dir.z.abs() < 1e-5, "{dir:?}");
    }
    for dir in directions(&app, exempt) {
        assert!(dir.z > 0.001 && dir.x.abs() < 1e-5, "{dir:?}");
    }
}

#[test]
fn nan_rule_diagnostics_survive_patches_without_change_ticks() {
    use nara_ecs::DetectChanges;
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let mut rules = ModelAutoSpring3d::default();
    rules.0.springs[0].drag = f32::from_bits(0x7fc0_0001);
    rules.0.springs[1].stiffness = -0.;
    rules.0.colliders[0].radius = f32::NAN;
    let root = world.spawn(rules.clone()).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let tick = |world: &World| {
        world
            .entity(root)
            .get_ref::<ModelAutoSpringState3d>()
            .unwrap()
            .last_changed()
    };
    let original = tick(world);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    rules.0.springs[1].stiffness = 0.;
    world.entity_mut(root).insert(rules.clone());
    let mut patch = ModelScene3d::new(model);
    patch.overrides.albedo_anisotropy = Some(nara_asset::image::AnisotropyClamp::MAX);
    patch.instantiate(world, root).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(tick(app.world()), original);
    rules.0.springs[0].drag = f32::from_bits(0x7fc0_0002);
    app.world_mut().unwrap().entity_mut(root).insert(rules);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_ne!(tick(app.world()), original);
    bindings(app.world_mut().unwrap(), 0, 0);
}

#[test]
fn reimport_can_remove_a_collider_bearing_spine_without_a_socket_conflict() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let root = world.spawn(ModelAutoSpring3d::default()).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let old = bindings(world, 2, 4);
    let spine = world.get::<ModelInstance3d>(root).unwrap().nodes()[1];
    assert!(
        old[2..]
            .iter()
            .any(|&child| world.get::<ChildOf>(child).unwrap().parent() == spine)
    );
    let mut nodes = world
        .resource::<Assets<ModelAsset>>()
        .get(model)
        .unwrap()
        .nodes()
        .to_vec();
    nodes.remove(1);
    for node in &mut nodes {
        node.parent = node.parent.map(|i| i.saturating_sub(1));
    }
    nodes[0].skin.as_mut().unwrap().joints.pop();
    let (handle, _) = world
        .resource::<Assets<SkeletonAsset>>()
        .iter()
        .next()
        .unwrap();
    let joints = nodes
        .iter()
        .map(|node| SkeletonJoint {
            name: node.name.clone(),
            parent: node.parent,
            local_transform: node.local_transform,
            inverse_bind: Affine3A::IDENTITY,
        })
        .collect();
    reload(world, handle, SkeletonAsset::new(joints).unwrap());
    reload(world, model, ModelAsset::new(nodes).unwrap());
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(
        world.get::<ModelSceneFailure>(root).is_none(),
        "{:?}",
        world.get::<ModelSceneFailure>(root)
    );
    retired(world, &old);
    retired(world, &[spine]);
    bindings(world, 2, 3);
}

#[test]
fn shared_palette_binds_once_and_actor_hit_stop_holds_both_wind_driven_chains() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let root = world
        .spawn((ModelScene3d::new(model), ModelAutoSpring3d::default()))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let ids = bindings(world, 2, 4);
    let state = world.get::<ModelAutoSpringState3d>(root).unwrap();
    assert_eq!((state.bound_chains, state.bound_colliders), (2, 4));
    assert_eq!(state.reports.len(), 1);
    assert_eq!(state.reports[0].1.unbound_joints, [12]);
    let nodes = world.get::<ModelInstance3d>(root).unwrap().nodes().to_vec();
    for &owner in &ids[..2] {
        assert_eq!(world.get::<ChildOf>(owner).unwrap().parent(), root);
        let spring = world.get::<SpringBone3d>(owner).unwrap();
        let first = spring.joints[0].live_entity().unwrap();
        assert_eq!(
            spring.wind_sensitivity,
            if first == nodes[7] { 1.6 } else { 2.2 }
        );
        assert_eq!(spring.colliders.len(), 4);
        for (partner, bone) in spring.colliders.iter().zip([0, 1, 3, 5]) {
            let collider = partner.live_entity().unwrap();
            assert_eq!(
                world.get::<ChildOf>(collider).unwrap().parent(),
                nodes[bone]
            );
            assert!(matches!(
                world.get::<SpringCollider3d>(collider),
                Some(SpringCollider3d::Capsule { .. })
            ));
        }
    }
    world.spawn(WorldWind3d {
        direction: Vec2::X,
        speed: 6.,
        gust_strength: 0.,
        turbulence: 0.,
        ..Default::default()
    });
    world.spawn(gust(Vec3::Z));
    let dt = Duration::from_millis(17);
    for _ in 0..6 {
        app.update_with_delta(dt).unwrap();
    }
    let moved = directions(&app, root);
    for dir in moved {
        assert!(dir.x > 0.001 && dir.z > 0.001, "{dir:?}");
    }
    let mut bank = TimeScaleBank::default();
    assert!(bank.request(HitStopRequest {
        channel: TimeScaleChannel::Actor,
        entity: Some(root),
        scale: 0.,
        duration_secs: 0.05,
        priority: 1
    }));
    app.world_mut().unwrap().insert_resource(bank);
    for _ in 0..3 {
        app.update_with_delta(dt).unwrap();
        for (held, before) in directions(&app, root).into_iter().zip(moved) {
            assert!(held.distance(before) < 1e-5, "{before:?} -> {held:?}");
        }
        app.world_mut()
            .unwrap()
            .resource_mut::<TimeScaleBank>()
            .tick(dt.as_secs_f32());
    }
    app.update_with_delta(dt).unwrap();
    for (after, before) in directions(&app, root).into_iter().zip(moved) {
        assert!(after.distance(before) > 1e-5);
    }
}

#[test]
fn opt_in_rule_edits_reload_unmount_and_despawn_retire_every_owner() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let root = world.spawn_empty().id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    bindings(world, 0, 0);
    let nodes = world.get::<ModelInstance3d>(root).unwrap().nodes().to_vec();
    world.entity_mut(root).insert(ModelAutoSpring3d::default());
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let old = bindings(world, 2, 4);
    let mut rules = world.get_mut::<ModelAutoSpring3d>(root).unwrap();
    rules.0.springs.retain(|rule| rule.prefix == "cape_");
    rules.0.colliders.clear();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    retired(world, &old);
    let old = bindings(world, 1, 0);
    assert_eq!(world.get::<ModelInstance3d>(root).unwrap().nodes(), nodes);
    world.get_mut::<ModelAutoSpring3d>(root).unwrap().0.springs[0].drag = -1.;
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    retired(world, &old);
    bindings(world, 0, 0);
    assert!(matches!(
        world.get::<ModelAutoSpringState3d>(root).unwrap().reports[0]
            .1
            .error,
        Some(AutoSpringBindError::SpringRule(0))
    ));
    world.entity_mut(root).insert(ModelAutoSpring3d::default());
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let old = bindings(world, 2, 4);
    let mut updated = world
        .resource::<Assets<ModelAsset>>()
        .get(model)
        .unwrap()
        .nodes()
        .to_vec();
    updated[0].local_transform = Affine3A::from_translation(Vec3::Y * 2.);
    reload(world, model, ModelAsset::new(updated).unwrap());
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    retired(world, &old);
    retired(world, &nodes);
    let old = bindings(world, 2, 4);
    world.entity_mut(root).remove::<ModelAutoSpring3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    retired(world, &old);
    bindings(world, 0, 0);
    assert!(world.get::<ModelAutoSpringState3d>(root).is_none());
    world.entity_mut(root).insert(ModelAutoSpring3d::default());
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let old = bindings(world, 2, 4);
    world.entity_mut(root).remove::<ModelScene3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    retired(world, &old);
    assert!(world.get::<ModelAutoSpringState3d>(root).is_none());
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let old = bindings(world, 2, 4);
    world.despawn(root);
    retired(world, &old);
    bindings(world, 0, 0);
}

#[test]
fn immediate_edits_and_skeleton_reloads_use_the_latest_rules_and_joint_names() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let root = world.spawn(ModelAutoSpring3d::default()).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let old = bindings(world, 2, 4);
    // No intervening frame or change tick between the two synchronous publications.
    let mut updated = ModelAutoSpring3d::default();
    updated.0.springs.retain(|rule| rule.prefix == "cape_");
    world.entity_mut(root).insert(updated.clone());
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    retired(world, &old);
    let old = bindings(world, 1, 4);
    world.entity_mut(root).insert(updated);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(bindings(world, 1, 4), old);
    let (handle, skeleton) = world
        .resource::<Assets<SkeletonAsset>>()
        .iter()
        .next()
        .unwrap();
    let mut joints = skeleton.joints().to_vec();
    for joint in &mut joints[7..10] {
        joint.name = joint.name.replace("cape_", "scarf_");
    }
    reload(world, handle, SkeletonAsset::new(joints).unwrap());
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    retired(world, &old);
    bindings(world, 0, 4);
    assert!(world.get::<ModelSceneFailure>(root).is_none());
}

#[test]
fn model_swap_and_rig_only_patches_respect_authored_springs() {
    let (mut app, model, vrm) = fixture();
    let world = app.world_mut().unwrap();
    let root = world.spawn(ModelAutoSpring3d::default()).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let old = bindings(world, 2, 4);
    world.entity_mut(root).insert(ModelScene3d::new(vrm));
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    retired(world, &old);
    bindings(world, 0, 0);
    assert!(world.get::<ModelAutoSpringState3d>(root).is_none());
    let nodes = world.get::<ModelInstance3d>(root).unwrap().nodes().to_vec();
    let handle = world.get::<ModelCharacterRig3d>(root).unwrap().handle();
    let original = world
        .resource::<Assets<CharacterRigAsset>>()
        .get(handle)
        .unwrap()
        .clone();
    assert_eq!(original.spring_bone.as_ref().unwrap().springs.len(), 1);
    reload(
        world,
        handle,
        CharacterRigAsset {
            spring_bone: None,
            ..original.clone()
        },
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let old = bindings(world, 2, 4);
    assert_eq!(world.get::<ModelInstance3d>(root).unwrap().nodes(), nodes);
    let mut bad = original.clone();
    bad.skeleton[0].entity_id = EntityUuid::try_from_bytes([99; 16]).unwrap();
    reload(world, handle, bad);
    assert!(matches!(
        ModelScene3d::new(vrm).instantiate(world, root),
        Err(ModelSceneError::CharacterRig { .. })
    ));
    assert_eq!(bindings(world, 2, 4), old);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(matches!(
        world.get::<ModelSceneFailure>(root),
        Some(ModelSceneFailure(ModelSceneError::CharacterRig { .. }))
    ));
    assert_eq!(bindings(world, 2, 4), old);
    reload(world, handle, original);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    retired(world, &old);
    bindings(world, 0, 0);
    assert!(world.get::<ModelSceneFailure>(root).is_none());
    assert!(world.get::<ModelAutoSpringState3d>(root).is_none());
    assert_eq!(world.get::<ModelInstance3d>(root).unwrap().nodes(), nodes);
}

#[test]
fn disabled_root_propagates_to_springs_colliders_and_tracks_edits_and_double_removal() {
    use nara_ecs::{Disabled, bevy_ecs::query::Allow};

    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let root = world.spawn((ModelAutoSpring3d::default(), Disabled)).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();

    // Active default queries see 0 springs/colliders because every spawned entity inherited Disabled.
    bindings(world, 0, 0);
    let all_ids = |world: &mut World| -> (Vec<Entity>, Vec<Entity>) {
        let springs = world
            .query_filtered::<Entity, (
                nara_ecs::bevy_ecs::query::With<SpringBone3d>,
                Allow<Disabled>,
            )>()
            .iter(world)
            .collect();
        let colliders = world
            .query_filtered::<Entity, (
                nara_ecs::bevy_ecs::query::With<SpringCollider3d>,
                Allow<Disabled>,
            )>()
            .iter(world)
            .collect();
        (springs, colliders)
    };
    let (springs, colliders) = all_ids(world);
    assert_eq!((springs.len(), colliders.len()), (2, 4));
    for &entity in springs.iter().chain(&colliders) {
        assert!(world.get::<Disabled>(entity).is_some());
    }

    // Channel edits and rule edits while Disabled must still apply cleanly!
    world.entity_mut(root).insert(TimeScaleChannel::Custom(3));
    let mut cape_only = ModelAutoSpring3d::default();
    cape_only.0.springs.retain(|r| r.prefix == "cape_");
    world.entity_mut(root).insert(cape_only);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    bindings(world, 0, 0);
    let (springs, colliders) = all_ids(world);
    assert_eq!((springs.len(), colliders.len()), (1, 4));
    assert_eq!(
        world.get::<TimeScaleChannel>(springs[0]).copied(),
        Some(TimeScaleChannel::Custom(3))
    );
    for &entity in springs.iter().chain(&colliders) {
        assert!(world.get::<Disabled>(entity).is_some());
    }

    // Removing Disabled from root re-enables every auto-spring and collider entity!
    world.entity_mut(root).remove::<Disabled>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let live_ids = bindings(world, 1, 4);
    for &entity in &live_ids {
        assert!(world.get::<Disabled>(entity).is_none());
    }

    // Re-inserting Disabled on root disables them again in-place without respawning!
    world.entity_mut(root).insert(Disabled);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    bindings(world, 0, 0);
    let (s_after, c_after) = all_ids(world);
    assert_eq!((s_after.len(), c_after.len()), (1, 4));
    for &entity in &live_ids {
        assert!(world.get::<Disabled>(entity).is_some());
    }

    // Removing BOTH ModelAutoSpring3d and ModelAutoSpringState3d simultaneously (even while Disabled!)
    // must tear down every spawned entity with zero leaks.
    world
        .entity_mut(root)
        .remove::<(ModelAutoSpring3d, ModelAutoSpringState3d)>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    retired(world, &live_ids);
    let (s_end, c_end) = all_ids(world);
    assert!(s_end.is_empty() && c_end.is_empty());
}

#[test]
fn sub_palette_hat_sphere_never_shadows_full_palette_body_capsule() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let source = AssetId::try_from_bytes([77; 16]).unwrap();
    let mesh = AssetProductRef::named(source, "hat_body").unwrap();
    let triangle = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0, 0, 0, 0],
                    weights: [1.0, 0.0, 0.0, 0.0],
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    nara_asset::add_asset_product(world, mesh, triangle).unwrap();

    let bones = [
        ("hips", None, Vec3::Y),
        ("spine", Some(0), Vec3::Y * 0.3),
        ("chest", Some(1), Vec3::Y * 0.3),
        ("head", Some(2), Vec3::Y * 0.25),
        ("head_end", Some(3), Vec3::Y * 0.2),
        ("cape_0", Some(2), Vec3::Z * 0.4),
        ("cape_1", Some(5), -Vec3::Y * 0.3),
    ];
    let mut nodes: Vec<_> = bones
        .iter()
        .enumerate()
        .map(|(i, &(name, parent, offset))| ModelNode {
            id: EntityUuid::try_from_bytes([i as u8 + 40; 16]).unwrap(),
            name: name.into(),
            parent,
            local_transform: Affine3A::from_translation(offset),
            primitives: vec![],
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        })
        .collect();

    // Slot 0: hat sub-palette with ONLY [head] -> generates Sphere fallback for head.
    // Slot 1: full body palette [hips..cape_1] -> generates Capsule (head -> head_end).
    for (slot, indices) in [(&[3u32][..],), (&[0, 1, 2, 3, 4, 5, 6][..],)]
        .into_iter()
        .enumerate()
    {
        let indices = indices.0;
        let skel = AssetProductRef::named(source, &format!("skel:{slot}")).unwrap();
        let joints = indices
            .iter()
            .map(|&idx| {
                let n = &nodes[idx as usize];
                SkeletonJoint {
                    name: n.name.clone(),
                    parent: n
                        .parent
                        .and_then(|p| indices.iter().position(|&j| j == p))
                        .map(|p| p as u32),
                    local_transform: n.local_transform,
                    inverse_bind: Affine3A::IDENTITY,
                }
            })
            .collect();
        nara_asset::add_asset_product(world, skel, SkeletonAsset::new(joints).unwrap()).unwrap();
        nodes[slot].primitives.push(ModelPrimitive {
            mesh,
            material: None,
        });
        nodes[slot].skin = Some(ModelSkin {
            skeleton: skel,
            joints: indices.to_vec(),
        });
    }
    reload(world, model, ModelAsset::new(nodes).unwrap());
    let root = world.spawn(ModelAutoSpring3d::default()).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();

    let head = world.get::<ModelInstance3d>(root).unwrap().nodes()[3];
    let head_colliders: Vec<_> = world
        .query::<(&ChildOf, &SpringCollider3d)>()
        .iter(world)
        .filter(|(parent, _)| parent.parent() == head)
        .map(|(_, shape)| *shape)
        .collect();
    assert_eq!(head_colliders.len(), 1);
    assert!(
        matches!(head_colliders[0], SpringCollider3d::Capsule { .. }),
        "full-palette head capsule must win over sub-palette hat sphere fallback: {:?}",
        head_colliders[0]
    );
}

#[test]
fn cross_armature_spring_chain_is_rejected_and_does_not_shadow_valid_chain() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let source = AssetId::try_from_bytes([66; 16]).unwrap();
    let mesh = AssetProductRef::named(source, "cross_rig").unwrap();
    let triangle = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0, 1, 0, 0],
                    weights: [0.5, 0.5, 0.0, 0.0],
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    nara_asset::add_asset_product(world, mesh, triangle).unwrap();

    // Two disjoint armatures: Rig A (nodes 0..3) and Rig B (nodes 3..5).
    let nodes_spec = [
        ("hips_a", None, Vec3::Y),
        ("cape_0", Some(0), Vec3::Z * 0.4),
        ("cape_1", Some(1), -Vec3::Y * 0.3),
        ("hips_b", None, Vec3::new(3.0, 1.0, 0.0)),
        ("cape_2", Some(3), -Vec3::Y * 0.3),
    ];
    let mut nodes: Vec<_> = nodes_spec
        .iter()
        .enumerate()
        .map(|(i, &(name, parent, offset))| ModelNode {
            id: EntityUuid::try_from_bytes([i as u8 + 70; 16]).unwrap(),
            name: name.into(),
            parent,
            local_transform: Affine3A::from_translation(offset),
            primitives: vec![],
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        })
        .collect();

    // Slot 0: broken 3-joint skin pretending cape_2 (on Rig B!) is a child of cape_1 (on Rig A!).
    // It has length 3 > 2, so without cross-armature rejection it would shadow Slot 1!
    let cross_skel = AssetProductRef::named(source, "skel:cross").unwrap();
    let cross_joints = vec![
        SkeletonJoint {
            name: "cape_0".into(),
            parent: None,
            local_transform: Affine3A::from_translation(Vec3::Z * 0.4),
            inverse_bind: Affine3A::IDENTITY,
        },
        SkeletonJoint {
            name: "cape_1".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(-Vec3::Y * 0.3),
            inverse_bind: Affine3A::IDENTITY,
        },
        SkeletonJoint {
            name: "cape_2".into(),
            parent: Some(1),
            local_transform: Affine3A::from_translation(-Vec3::Y * 0.3),
            inverse_bind: Affine3A::IDENTITY,
        },
    ];
    nara_asset::add_asset_product(world, cross_skel, SkeletonAsset::new(cross_joints).unwrap())
        .unwrap();
    nodes[0].primitives.push(ModelPrimitive {
        mesh,
        material: None,
    });
    nodes[0].skin = Some(ModelSkin {
        skeleton: cross_skel,
        joints: vec![1, 2, 4], // joints 1 & 2 on Rig A, joint 4 on Rig B!
    });

    // Slot 1: valid 2-joint skin entirely inside Rig A (nodes 1, 2).
    let valid_skel = AssetProductRef::named(source, "skel:valid").unwrap();
    let valid_joints = vec![
        SkeletonJoint {
            name: "cape_0".into(),
            parent: None,
            local_transform: Affine3A::from_translation(Vec3::Z * 0.4),
            inverse_bind: Affine3A::IDENTITY,
        },
        SkeletonJoint {
            name: "cape_1".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(-Vec3::Y * 0.3),
            inverse_bind: Affine3A::IDENTITY,
        },
    ];
    nara_asset::add_asset_product(world, valid_skel, SkeletonAsset::new(valid_joints).unwrap())
        .unwrap();
    nodes[3].primitives.push(ModelPrimitive {
        mesh,
        material: None,
    });
    nodes[3].skin = Some(ModelSkin {
        skeleton: valid_skel,
        joints: vec![1, 2],
    });

    reload(world, model, ModelAsset::new(nodes).unwrap());
    let root = world.spawn(ModelAutoSpring3d::default()).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();

    let state = world.get::<ModelAutoSpringState3d>(root).unwrap();
    assert_eq!(state.bound_chains, 1);
    let ids = bindings(world, 1, 0);
    let spring = world.get::<SpringBone3d>(ids[0]).unwrap();
    let live_nodes = world.get::<ModelInstance3d>(root).unwrap().nodes();
    assert_eq!(
        spring.joints,
        [live_nodes[1].into(), live_nodes[2].into()],
        "valid intra-armature chain must bind after rejecting cross-armature chain"
    );
}

#[test]
fn collider_rule_index_and_external_child_despawn_during_rebind_are_safe() {
    let (mut app, model, _) = fixture();
    let world = app.world_mut().unwrap();
    let root = world.spawn(ModelAutoSpring3d::default()).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();

    let state = world.get::<ModelAutoSpringState3d>(root).unwrap();
    assert!(!state.reports.is_empty());
    let (_, report) = &state.reports[0];
    assert_eq!(report.rig().colliders.len(), 4);
    for idx in 0..report.rig().colliders.len() {
        let rule_idx = report
            .collider_rule_index(idx)
            .expect("every generated collider must record its matching rule index");
        assert!(rule_idx < ModelAutoSpring3d::default().0.colliders.len());
    }
    assert_eq!(
        report.collider_rule_index(report.rig().colliders.len()),
        None
    );

    // Externally despawn one of the owned auto-spring children before removing ModelAutoSpring3d;
    // teardown must guard `world.despawn(child)` without panicking.
    let spawned = bindings(world, 2, 4);
    world.despawn(spawned[0]);
    world.entity_mut(root).remove::<ModelAutoSpring3d>();
    app.update().unwrap();
    let world = app.world();
    assert!(world.get::<ModelAutoSpringState3d>(root).is_none());
    retired(world, &spawned);
}
