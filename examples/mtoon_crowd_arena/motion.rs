//! Shared DFS bind pose. Authored positions are in mesh space, in metres, facing +Z.
use super::*;
use nara::animation::graph::{
    AnimCondition, AnimParam, AnimParameter, AnimationNode, AnimationState, Blend1DNode,
    BlendTimeSync, ClipNode, StateMachineNode, StateTransition, TransitionBlendMode,
    TransitionSource,
};
use nara::{
    animation::build_uncompressed_skeletal_clip,
    asset::{
        add_asset,
        model::{SkeletonAsset, SkeletonJoint},
    },
};
use std::time::Duration;

const BONES: [(&str, Option<usize>, [f32; 3]); 16] = [
    ("hip", None, [0., 1.04, 0.]),
    ("thigh.L", Some(0), [-0.15, 1.04, 0.]),
    ("shin.L", Some(1), [-0.15, 0.56, 0.]),
    ("foot.L", Some(2), [-0.15, 0.08, 0.]),
    ("thigh.R", Some(0), [0.15, 1.04, 0.]),
    ("shin.R", Some(4), [0.15, 0.56, 0.]),
    ("foot.R", Some(5), [0.15, 0.08, 0.]),
    ("spine", Some(0), [0., 1.15, 0.]),
    ("head", Some(7), [0., 1.66, 0.]),
    ("arm.L", Some(7), [-0.29, 1.54, 0.]),
    ("elbow.L", Some(9), [-0.29, 1.25, 0.]),
    ("arm.R", Some(7), [0.29, 1.54, 0.]),
    ("knot", Some(7), [-0.11, 1.63, -0.17]),
    ("silk.1", Some(12), [-0.56, 1.48, -0.36]),
    ("silk.2", Some(13), [-1.06, 1.66, -0.47]),
    ("silk.3", Some(14), [-1.61, 1.54, -0.55]),
];

pub fn bind(i: usize) -> Vec3 {
    BONES[i].2.into()
}
fn rest(i: usize) -> Transform {
    Transform::from_translation(bind(i) - BONES[i].1.map_or(Vec3::ZERO, bind))
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    March,
    Salute,
    Vault,
}

fn clip(action: Action) -> DemoResult<SkeletalClipAsset> {
    let frames = (0..16)
        .map(|i| {
            let phase = i as f32 * TAU / 16.;
            let swing = phase.sin();
            let mut f: Vec<_> = (0..BONES.len()).map(rest).collect();
            f[0].translation.y += 0.036 * swing.abs() - 0.06;
            for (leg, s) in [(1, swing), (4, -swing)] {
                f[leg].rotation = Quat::from_rotation_x(-0.54 * s - 0.12);
                f[leg + 1].rotation = Quat::from_rotation_x(0.18 + 0.64 * s.max(0.));
            }
            f[7].rotation = Quat::from_rotation_y(0.16 * swing);
            f[8].rotation = Quat::from_rotation_y(-0.15 * swing);
            f[9].rotation = Quat::from_rotation_z(-0.31) * Quat::from_rotation_x(0.53 * swing);
            f[10].rotation = Quat::from_rotation_x(-0.41);
            f[11].rotation =
                Quat::from_rotation_z(0.43) * Quat::from_rotation_x(-0.28 - 0.42 * swing);
            if action == Action::Salute {
                let raise = 0.84 + 0.16 * phase.cos();
                f[9].rotation = Quat::from_rotation_z(-1.17 * raise) * Quat::from_rotation_x(-0.36);
                f[10].rotation =
                    Quat::from_rotation_z(-2.04 * raise) * Quat::from_rotation_x(-0.53);
                f[11].rotation = Quat::from_rotation_z(0.48) * Quat::from_rotation_x(-0.26);
            } else if action == Action::Vault {
                let lift = (i as f32 * std::f32::consts::PI / 15.).sin();
                f[0].translation.y += 0.36 * lift;
                f[1].rotation = Quat::from_rotation_x(-1.2 * lift);
                f[2].rotation = Quat::from_rotation_x(1.35 * lift);
                f[7].rotation = Quat::from_rotation_x(0.33 * lift);
                f[9].rotation = Quat::from_rotation_z(-1.4 * lift - 0.3);
            }
            f
        })
        .collect::<Vec<_>>();
    Ok(build_uncompressed_skeletal_clip(
        &frames,
        if action == Action::Vault { 20 } else { 16 },
        action != Action::Vault,
    )?)
}

#[derive(Resource)]
pub struct Hero {
    #[cfg(not(target_arch = "wasm32"))]
    pub owner: Entity,
    pub joints: Vec<Entity>,
    landing: f32,
}

pub fn build(world: &mut World, costume: StandardMaterial) -> DemoResult {
    let bones = BONES
        .iter()
        .enumerate()
        .map(|(i, &(name, parent, _))| SkeletonJoint {
            name: name.into(),
            parent: parent.map(|p| p as u32),
            local_transform: rest(i).affine(),
            inverse_bind: Affine3A::from_translation(-bind(i)),
        })
        .collect();
    let skeleton = Arc::new(SkeletonAsset::new(bones)?);
    let owner = world
        .spawn((
            Mesh3d::from_mesh(art::knight(true)?),
            costume,
            Transform::IDENTITY,
            Paint::Hero,
        ))
        .id();
    let mut joints = Vec::new();
    for (i, &(_, parent, _)) in BONES.iter().enumerate() {
        let parent = parent.map_or(owner, |p| joints[p]);
        joints.push(world.spawn((rest(i), ChildOf(parent))).id());
    }
    let skin = MeshSkin3d::new(skeleton, joints.clone())?;
    let buffer = SkinPoseBuffer3d::from_skin(&skin).ok_or("invalid bind pose")?;
    let march = clip(Action::March)?;
    let salute = clip(Action::Salute)?;
    let mut evaluator = SkinnedCrowdEvaluator::new(
        buffer.layout_arc().clone(),
        CrowdLodPolicy {
            lod1_distance: 16.,
            lod2_distance: 36.,
            lod1_active_bones: 12,
            ..Default::default()
        },
    )?;
    evaluator.register_clip(Arc::new(march.clone()))?;
    evaluator.register_clip(Arc::new(salute.clone()))?;
    let mut parade = Blend1DNode::new("pace")
        .sample(0., ClipNode::skeletal(add_asset(world, march)?))
        .sample(1., ClipNode::skeletal(add_asset(world, salute)?));
    parade.time_sync = BlendTimeSync::Phase;
    let vault = ClipNode::skeletal(add_asset(world, clip(Action::Vault)?)?);
    let root = AnimationNode::StateMachine(StateMachineNode {
        initial: 0,
        aliases: vec![],
        states: vec![
            AnimationState::new("parade", AnimationNode::Blend1D(parade)),
            AnimationState::new("vault", vault.into()),
        ],
        transitions: vec![
            StateTransition {
                from: TransitionSource::State(0),
                to: 1,
                conditions: vec![AnimCondition::Trigger {
                    parameter: "vault".into(),
                }],
                exit_time: None,
                crossfade: Duration::from_millis(120),
            },
            StateTransition {
                from: TransitionSource::State(1),
                to: 0,
                conditions: vec![AnimCondition::Bool {
                    parameter: "vaulting".into(),
                    value: false,
                }],
                exit_time: None,
                crossfade: Duration::from_millis(160),
            },
        ],
    });
    let params = [
        AnimParameter::new("pace", AnimParam::Float(0.)),
        AnimParameter::new("vault", AnimParam::Trigger),
        AnimParameter::new("vaulting", AnimParam::Bool(false)),
    ];
    let mut player = AnimationGraphPlayer::new(add_asset(
        world,
        AnimationGraph::new_skeletal(root, params)?,
    )?);
    player.set_transition_blend_mode(TransitionBlendMode::Inertialize {
        halflife_secs: 0.12,
    })?;
    world.entity_mut(joints[8]).insert(LookAtIk3d {
        forward_axis: Vec3::Z,
        up_axis: Vec3::Y,
        max_yaw_rad: 0.72,
        max_pitch_rad: 0.36,
        max_angular_speed_rad_per_sec: Some(3.2),
        ..Default::default()
    });
    world.entity_mut(owner).insert((
        skin,
        buffer,
        player,
        MotionWarp3d::traversal(0., 0.75, Transform::IDENTITY, Vec3::ZERO, 0.),
        HitReaction3d::new([joints[7], joints[8]]),
    ));
    for (i, x, h, z) in [(1, -0.235, 0.14, 0.19), (4, 0.23, 0., -0.13)] {
        let mut ik = TwoBoneIk3d::new(joints[i], joints[i + 1], joints[i + 2], v(x, h + 0.08, z))
            .with_pole(IkPole3d::LocalHint(Vec3::Z));
        ik.align_tip_rotation = Some(Quat::IDENTITY);
        world.spawn((ik, Foot(z)));
    }
    let mut silk = SpringBone3d::new(joints[12..].iter().copied());
    silk.stiffness = 37.;
    silk.gravity = v(-3., -4., -2.);
    world.spawn(silk);
    world.insert_resource(Hero {
        #[cfg(not(target_arch = "wasm32"))]
        owner,
        joints,
        landing: 0.,
    });
    world.insert_resource(Crowd {
        evaluator,
        agents: Vec::new(),
        phases: Vec::new(),
        tiers: [0; 3],
        shared: 0,
    });
    Ok(())
}

#[derive(Component)]
pub struct Foot(f32);

pub fn choreograph(
    mut state: ResMut<Director>,
    mut hero: ResMut<Hero>,
    mut actor: Single<(
        &mut AnimationGraphPlayer,
        &mut MotionWarp3d,
        &mut HitReaction3d,
    )>,
    mut feet: Query<(&mut TwoBoneIk3d, &Foot)>,
    mut silk: Single<&mut SpringBone3d>,
    mut gaze: Single<&mut LookAtIk3d>,
) -> SystemResult {
    let (player, warp, hit) = &mut *actor;
    if state.kick {
        hit.apply_impulse(hero.joints[7], v(-3., 1., -4.5));
        state.kick = false;
        state.recoil = 0.65;
    }
    gaze.target = state.view().translation;
    if state.leap && state.warp == 0. && player.current_state() == Some("parade") {
        player.trigger_param("vault")?;
        state.warp = 0.75;
        hero.landing = 0.59 - hero.landing;
    }
    state.leap = false;
    // Ease into the salute and lower the arm before the six-second phrase repeats.
    let beat = state.time % 6.;
    let pace = ((beat - 3.2).min(6. - beat) / 0.6).clamp(0., 1.);
    player.set_parameter("pace", AnimParam::Float(pace * pace * (3. - 2. * pace)))?;
    player.set_parameter("vaulting", AnimParam::Bool(state.warp > 0.))?;
    // Traverse the same landing interval backwards on alternating vaults.
    let t = if hero.landing > 0. {
        1. - state.warp / 0.75
    } else {
        state.warp / 0.75
    };
    warp.current_time = t * 0.75;
    warp.target_position.z = 0.59;
    let progress = t * t * (3. - 2. * t);
    for (mut ik, foot) in &mut feet {
        ik.weight = 1. - (t * std::f32::consts::PI).sin().max(0.).sqrt();
        ik.target.z = foot.0 + warp.target_position.z * progress;
    }
    silk.gravity.y = -3. + (state.time * 5.).sin() * 3.;
    Ok(())
}

#[derive(Resource)]
pub struct Crowd {
    evaluator: SkinnedCrowdEvaluator,
    agents: Vec<CrowdAgentAnimState>,
    phases: Vec<f64>,
    pub tiers: [usize; 3],
    pub shared: usize,
}

fn formation(i: usize) -> (Vec3, Vec4) {
    let row = (i / 100) as f32;
    let column = (i % 100) as f32 - 49.5;
    let wing = column.signum();
    let x = column * 0.92 + wing * (1.8 + (column.abs() / 10.).floor() * 1.15);
    let z = -4.3 - row * 1.13;
    let p = v(x, -1.24 + 0.23 * (row / 2.).floor(), z);
    let colors = [
        v(1., 0.22, 0.21),
        v(0.08, 0.85, 1.),
        v(1., 0.65, 0.12),
        v(0.53, 0.28, 1.),
    ];
    let band = ((column.abs() / 5.) as usize + i / 1000) % 4;
    (p, (colors[band] * 0.78 + Vec3::splat(0.045)).extend(1.))
}

impl Crowd {
    /// Shuffle a sub-frame grid without replacement. Both parade clips loop in one second.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn unique_phases(&mut self) -> DemoResult {
        let mut seed = 0x7926_39a5_u32;
        self.phases = (0..self.agents.len())
            .map(|i| i as f64 / self.agents.len() as f64)
            .collect();
        for i in (1..self.phases.len()).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            self.phases.swap(i, seed as usize % (i + 1));
        }
        self.evaluator.set_policy(CrowdLodPolicy {
            lod2_quantized_fps: 1_048_576.,
            ..self.evaluator.policy()
        })?;
        Ok(())
    }

    pub fn populate(&mut self, count: usize) -> DemoResult<MultiMesh3dInstances> {
        self.agents.clear();
        let mut instances = Vec::with_capacity(count);
        for i in 0..count {
            let (p, color) = formation(i);
            instances.push(MultiMesh3dInstance {
                transform: Affine3A::from_scale_rotation_translation(
                    Vec3::splat(0.63),
                    Quat::from_rotation_y(-p.x * 0.009),
                    p,
                ),
                color,
                ..Default::default()
            });
            self.agents.push(CrowdAgentAnimState {
                clip_index: usize::from((i / 100).is_multiple_of(5)),
                time_seconds: (i / 100 % 16) as f64 / 16.,
                world_position: p,
                min_tier: None,
                agent_id: Some(i as u64),
            });
        }
        Ok(MultiMesh3dInstances::new(instances)?)
    }
}

pub fn parade(
    state: Res<Director>,
    mut crowd: ResMut<Crowd>,
    mut batch: Single<(&mut MultiMesh3d, &mut SkinnedMultiMesh3d)>,
) -> SystemResult {
    let (mesh, skin) = &mut *batch;
    if crowd.agents.len() != state.count {
        mesh.instances = crowd.populate(state.count).map_err(|e| e.to_string())?;
    }
    let crowd = &mut *crowd;
    for (i, a) in crowd.agents.iter_mut().enumerate() {
        a.time_seconds = f64::from(state.time)
            + crowd
                .phases
                .get(i)
                .copied()
                .unwrap_or((i / 100 % 16) as f64 / 16.);
    }
    let eye = state.view().translation;
    // Keep the front ranks at full rate even from the elevated grandstand.
    let (lod1_distance, lod2_distance) = if state.shot == 2 {
        (101., 119.)
    } else {
        (16., 36.)
    };
    let policy = crowd.evaluator.policy();
    if policy.lod1_distance != lod1_distance {
        crowd.evaluator.set_policy(CrowdLodPolicy {
            lod1_distance,
            lod2_distance,
            ..policy
        })?;
    }
    let output = crowd.evaluator.evaluate(&crowd.agents, &[eye])?;
    if !crowd.phases.is_empty() {
        assert_eq!(output.total_palette_count(), crowd.agents.len());
    }
    crowd.tiers = output.tier_counts;
    crowd.shared = output.shared_palette_count;
    skin.palettes.set_shared_palettes(
        output.joints_per_instance,
        output.matrices,
        output.instance_palette_slots,
        Vec::new(),
    )?;
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn vault_returns_to_the_same_parade_graph() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let world = app.world_mut()?;
    build(world, StandardMaterial::unlit(Color::WHITE))?;
    let hero = world.resource::<Hero>();
    let (owner, head) = (hero.owner, hero.joints[8]);
    let mut director = Director::new(1, false, 1000);
    director.time = 3.5;
    let eye = director.view().translation;
    app.insert_resource(director)?
        .add_systems(Update, choreograph)?;
    let tick = FixedTime::DEFAULT_TIMESTEP;
    for _ in 0..3 {
        app.update_with_delta(tick)?;
    }
    let player = app.world().get::<AnimationGraphPlayer>(owner).unwrap();
    assert_eq!(player.current_state(), Some("parade"));
    assert!(
        matches!(player.parameter("pace"), Some(AnimParam::Float(p)) if (p - 0.5).abs() < 0.001)
    );
    let gaze = app.world().get::<LookAtIk3d>(head).unwrap();
    assert_eq!((gaze.target, gaze.forward_axis), (eye, Vec3::Z));
    app.world_mut()?.resource_mut::<Director>().leap = true;
    for _ in 0..2 {
        app.update_with_delta(tick)?;
    }
    let player = app.world().get::<AnimationGraphPlayer>(owner).unwrap();
    assert_eq!(player.current_state(), Some("vault"));
    assert!(player.is_inertializing());
    app.world_mut()?.resource_mut::<Director>().warp = 0.;
    for _ in 0..2 {
        app.update_with_delta(tick)?;
    }
    let player = app.world().get::<AnimationGraphPlayer>(owner).unwrap();
    assert_eq!(player.current_state(), Some("parade"));
    assert!(player.is_inertializing());
    Ok(())
}
