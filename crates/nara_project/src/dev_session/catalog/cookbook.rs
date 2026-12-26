use super::{fret, shaders};
use serde_json::{Value, json};

const APP_2D: &str = r#"use nara::prelude::*;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("First sprite"))?;
    let world = app.world_mut()?;
    world.spawn((Camera::flat_2d(), Transform::default()));
    world.spawn((Sprite::from_color(Vec2::splat(32.0), Color::WHITE), Transform::default()));
    app.run()?;
    Ok(())
}"#;

const APP_3D: &str = r#"use nara::prelude::*;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("First mesh"))?;
    let world = app.world_mut()?;
    world.spawn((Camera::pbr_3d(), Transform::from_translation(Vec3::new(0.0, 0.0, 5.0))));
    world.spawn(DirectionalLight::default());
    world.spawn((Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?), StandardMaterial::default()));
    app.run()?;
    Ok(())
}"#;

const HUD: &str = r#"use nara::prelude::*;
#[derive(Default, Resource, UiBindable)]
struct Hud { pulses: u32 }
#[derive(Resource)]
struct Panel(UiId);
fn mount(app: &mut App, bytes: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
    let doc = UiDocument::from_fretb_with_bindings(bytes, "Hud", FretHostBindings {
        externs: vec!["hud.pulses".into()], actions: vec!["hud.pulse".into()], ..Default::default()
    })?;
    let overlay = UiOverlay::new(doc);
    let id = overlay.id();
    app.world_mut()?.spawn(overlay);
    app.insert_resource(Panel(id))?.init_resource::<Hud>()?
        .bind_ui_resource::<Hud>(id, "hud")?.add_systems(Update, pulse)?;
    Ok(())
}
fn pulse(panel: Res<Panel>, mut hud: ResMut<Hud>, mut events: MessageReader<UiActionEvent>) {
    for event in events.read() {
        if event.ui == panel.0 && event.name.as_deref() == Some("hud.pulse") {
            hud.pulses = hud.pulses.saturating_add(1);
        }
    }
}"#;

const REPLAY: &str = r#"use nara::prelude::*;
use nara::input::replay::SimulationObserver;
fn record(app: &mut App, observe: SimulationObserver) -> Result<(), Box<dyn std::error::Error>> {
    let mut bindings = ActionMapBuilder::gameplay();
    bindings.wasd("move")?;
    app.insert_resource(ActionMaps::new(bindings.build()?))?;
    app.world_mut()?.spawn((RigidBody2d::KinematicPosition, Transform::default(), Collider2d::circle(8.0)));
    app.add_systems(FixedUpdate, steer.in_set(FixedSimSet::GameplayIntent))?;
    app.world_mut()?.resource_mut::<FixedInputReplay>().start_recording(observe);
    Ok(())
}
fn steer(input: Res<FixedActionState>, time: Res<FixedTime>, mut bodies: Query<(&RigidBody2d, &mut Transform)>) {
    let delta = input.axis_2d("move") * 130.0 * time.delta_seconds();
    for (body, mut pose) in &mut bodies {
        if body.mode == RigidBody2d::KinematicPosition.mode {
            pose.translation += delta.extend(0.0);
        }
    }
}
fn replay(world: &mut World, log: ReplayLog, observe: SimulationObserver) -> Result<(), ReplayError> {
    world.resource_mut::<FixedInputReplay>().start_playback(log, observe)
}"#;

pub(super) fn items() -> Vec<Value> {
    vec![
        json!({"id":"minimal-2d","title":"Draw a square","profile":"full-2d","rust":APP_2D}),
        json!({"id":"minimal-3d","title":"Light a cube with a perspective PBR camera","profile":"full-3d","rust":APP_3D}),
        json!({"id":"shader-2d","title":"Dissolve a sprite","profile":"dev-2d","files":{"dissolve.2d.wesl":shaders::DISSOLVE,"dissolve.mat2d.ron":shaders::MATERIAL},
            "steps":["Match the shader UUID in its .meta sidecar.","Cook both files and attach the resulting ShaderMaterial2d to a Sprite. Increase progress from zero to one."]}),
        json!({"id":"shader-3d","title":"Displace a beacon and add glow","profile":"dev-3d","files":{"beacon.3d.wesl":shaders::BEACON,"beacon.3d.wesl.meta":shaders::BEACON_META},
            "steps":["Pass None and the sidecar options to compile_material_3d_wesl, or load Shader3dAsset after Cook.","Derive MaterialParameters on a struct with glow: f32. Use ShaderMaterial3d::from_cooked_parameters on either asset."],"doc_ref":"docs/guides/shaders-and-rendering.md#material-hooks"}),
        json!({"id":"post-process","title":"Shade silhouettes from depth and normals","profile":"dev-3d","files":{"rim.post.wesl":shaders::POST},
            "rust":"use nara::prelude::*; fn install(world: &mut World, camera: Entity, shader: Handle<PostProcessShaderAsset>) { world.entity_mut(camera).insert(CustomPostProcess::new(shader, PostProcessStage::AfterView)); }"}),
        json!({"id":"fret-hud","title":"Count presses on a HUD panel","profile":"full-2d","files":{"hud.fret":fret::HUD},"rust":HUD,
            "steps":["Compile hud.fret with nara build ui.","Call mount after installing DefaultPlugins. Register a font face for visible text."]}),
        json!({"id":"fixed-physics-replay","title":"Replay fixed-tick physics input","profile":"full-2d","rust":REPLAY,
            "steps":["Use DefaultPlugins with replay. Observe simulation state in stable identity order.","Call finish_recording on FixedInputReplay. Restore initial bodies, seed and fixed timestep.","Replay the log with the same observer and frame grouping. Stop at playback_progress completion."]}),
        json!({"id":"agent-loop","title":"Inspect before changing assets","steps":["nara check","nara inspect project","nara asset probe assets/hero.png","nara build cook --trusted","nara verify all --trusted","nara clean --dry-run","nara mcp serve"],
            "note":"Supply project-relative inputs. Resolve diagnostics with nara explain. Grant trust only for reviewed project code."}),
    ]
}
