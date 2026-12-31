use nara::prelude::*;
use std::{error::Error, time::Duration};

// Rebuild with `nara ui compile examples/first_game.fret -o examples/first_game.fretb`.
const FRETB: &[u8] = include_bytes!("first_game.fretb");

#[derive(Component)]
struct Player(Clip, TopDownCharacter, Handle<AudioClip>);

#[derive(Default, Resource, UiBindable)]
struct HudStats {
    wall_hits: u32,
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("Nara First Game"))?;
    configure(&mut app)?;
    app.run().map(|_| ()).map_err(Into::into)
}

pub(crate) fn configure(app: &mut App) -> Result<(), Box<dyn Error>> {
    let hud = UiDocument::from_fretb_with_bindings(
        FRETB,
        "GameHud",
        FretHostBindings {
            externs: vec!["game.wall_hits".into()],
            ..Default::default()
        },
    )?;
    let overlay = UiOverlay::new(hud);
    let id = overlay.id();
    let world = app.world_mut()?;
    world.spawn(overlay);
    let mut bindings = ActionMapBuilder::gameplay();
    bindings.wasd("move")?;
    world.insert_resource(ActionMaps::new(bindings.build()?));
    world.insert_resource(Physics2dConfig::with_pixels_per_meter(32.0)?);
    let pixels = vec![50, 220, 255, 255, 232, 250, 125, 255];
    let extent = ImageExtent::new(2, 1);
    let image = ImageAsset::new(extent, ImageFormat::Rgba8, ImageColorSpace::Srgb, pixels)?;
    let texture = add_asset(world, image)?;
    let pickup = AudioClip::from_bytes(include_bytes!("assets/pickup.wav"))?;
    let sound = add_asset(world, pickup)?;
    let half = Vec2::new(0.5, 1.0);
    let frames = [Vec2::ZERO, Vec2::new(0.5, 0.0)]
        .map(|min| Frame::new(TextureRegion::new(min, half), Duration::from_millis(150)).unwrap());
    let clip = Clip::new(PlaybackMode::Loop, frames)?;
    let character = TopDownCharacter::new(Collider2d::circle(16.0), 0.1)?;
    let mut camera = Camera::flat_2d();
    if let CameraProjection::Orthographic { height, .. } = &mut camera.projection {
        *height = 300.;
    }
    world.spawn(camera);
    world.spawn((
        Player(clip, character, sound),
        Transform::from_xy(-135.0, 0.0),
        Sprite::from_image(texture, Vec2::splat(32.0)),
    ));
    let size = Vec2::new(28.0, 180.0);
    let collider = Collider2d::rect(size);
    let sprite = Sprite::from_color(size, Color::rgb(0.82, 0.29, 0.20));
    world.spawn((Transform::from_xy(90.0, 0.0), collider, sprite));
    let mut floor = Tilemap::new(Vec2::splat(24.0)).with_layer(-1);
    let cells = [Color::rgb(0.10, 0.13, 0.17), Color::rgb(0.14, 0.19, 0.24)]
        .map(|color| TileCell::new(TileIndex::new(0)).with_color(color));
    for (x, y) in (-10..10).flat_map(|x| (-5..5).map(move |y| (x, y))) {
        floor.set_cell(TileCoord::new(x, y), cells[((x + y) & 1) as usize]);
    }
    world.spawn(floor);
    app.init_resource::<HudStats>()?
        .bind_ui_resource::<HudStats>(id, "game")?
        .add_systems(FixedUpdate, play.in_set(FixedSimSet::GameplayIntent))?;
    Ok(())
}

fn play(
    mut commands: Commands,
    input: Res<FixedActionState>,
    time: Res<FixedTime>,
    physics: Res<PhysicsWorld2d>,
    mut player: Single<(&Player, &mut Transform, &mut Sprite)>,
    mut hit: Local<bool>,
    mut hud: ResMut<HudStats>,
) -> SystemResult {
    let (player, transform, sprite) = &mut *player;
    let desire = input.axis_2d("move") * 130.0 * time.delta_seconds();
    let pose = PhysicsPose2d::new(transform.xy(), transform.z_angle());
    let motion = physics.move_top_down_character(&player.1, pose, desire, time.delta(), None)?;
    let collided = motion.collision_count > 0;
    if collided && !*hit {
        commands.spawn(AudioPlayer::one_shot(player.2));
        hud.wall_hits = hud.wall_hits.saturating_add(1);
    }
    *hit = collided;
    transform.translation += motion.translation.extend(0.0);
    sprite.texture_region = Some(player.0.sample(time.elapsed()).region);
    Ok(())
}
