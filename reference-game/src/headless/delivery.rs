//! Delivery checks start from disk each time, including prefab expansion and scene switching.
use std::{fs, thread, time::Instant};

use nara::{core::EntityUuid, input::replay::CanonicalDigest};

use super::*;
use crate::{
    arena::{Actor, Arena, SceneActor, source},
    campaign::Campaign,
    route::{self, SECOND_ESCAPE_ROUTE},
};

pub(crate) fn stage_project() -> GameResult<tempfile::TempDir> {
    fn copy_assets(from: &Path, to: &Path) -> std::io::Result<()> {
        fs::create_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let dest = to.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                copy_assets(&entry.path(), &dest)?;
            } else if kind.is_file() {
                fs::copy(entry.path(), dest)?;
            }
        }
        Ok(())
    }

    let root = tempfile::tempdir_in(std::env::temp_dir())?;
    let from = source::test_root();
    fs::copy(from.join("nara.toml"), root.path().join("nara.toml"))?;
    copy_assets(&from.join("assets"), &root.path().join("assets"))?;
    Ok(root)
}

pub(crate) fn edit_sectors(root: &Path) -> GameResult<()> {
    for (file, old, new) in [
        (
            "night-relay.scene.ron",
            "(-32.0, 96.0, 0.0)",
            "(-30.0, 96.0, 0.0)",
        ),
        (
            "sector-2.scene.ron",
            "(-96.0, -96.0, 0.0)",
            "(-94.0, -96.0, 0.0)",
        ),
    ] {
        let path = root.join("assets").join(file);
        let mut scene = fs::read_to_string(&path)?;
        let before_move = format!(r#""nara.Transform.translation": {old}"#);
        let after_move = format!(r#""nara.Transform.translation": {new}"#);
        for (before, after) in [
            (r#"name: "Power cell A""#, r#"name: "Relay Node Alpha""#),
            (r#"name: "Extraction gate""#, r#"name: "Airlock Exit""#),
            (before_move.as_str(), after_move.as_str()),
        ] {
            assert_eq!(scene.matches(before).count(), 1, "{file}: {before}");
            scene = scene.replace(before, after);
        }
        fs::write(path, scene)?;
    }
    Ok(())
}

pub(crate) fn campaign_app(root: &Path, campaign: Campaign) -> GameResult<App> {
    let sector = campaign.sector;
    let mut app = headless_app()?;
    app.insert_resource(campaign)?;
    install_project(&mut app, root, sector)?;
    Ok(app)
}

pub(crate) fn verify_bindings(app: &App, sector: Sector) -> GameResult<()> {
    let world = app.world();
    let campaign = world.resource::<Campaign>();
    assert_eq!(campaign.sector, sector);
    assert!(campaign.pending.is_none());
    assert_eq!(campaign.switch_failure, None);
    let manager = world.resource::<SceneManager>();
    let instance = manager.main_instance().ok_or("missing main scene")?;
    assert_eq!(manager.state(instance), Some(&SceneLoadState::Ready));
    let entities = manager.entities(instance).ok_or("missing scene entities")?;
    let (prefix, cell) = match sector {
        Sector::One => ("4f99b200", Vec2::new(-30.0, 96.0)),
        Sector::Two => ("4f99b201", Vec2::new(-94.0, -96.0)),
    };
    let arena = world.resource::<Arena>();
    assert_eq!(arena.cells[0].pose.xy(), cell);
    for (suffix, role, name, position) in [
        (2, Actor::Cell(0), "Relay Node Alpha", cell),
        (8, Actor::Gate, "Airlock Exit", arena.gate.pose.xy()),
    ] {
        let uuid: EntityUuid = format!("{prefix}-2a5e-4872-8d3d-{suffix:012}").parse()?;
        let entity = *entities.get(&uuid).ok_or("authored UUID changed")?;
        assert_eq!(world.get::<Name>(entity).unwrap().as_str(), name);
        assert_eq!(world.get::<SceneActor>(entity).unwrap().role, role);
        assert_eq!(world.get::<Transform>(entity).unwrap().xy(), position);
    }
    Ok(())
}

fn await_switch(app: &mut App) -> GameResult<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let tick = app.world().resource::<FixedTime>().tick();
    assert!(app.world().resource::<Campaign>().pending.is_some());
    while app.world().resource::<Campaign>().pending.is_some() {
        assert!(Instant::now() < deadline, "Sector 2 did not settle");
        app.update_with_delta(Duration::ZERO)?;
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(app.world().resource::<FixedTime>().tick(), tick);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct Clear {
    ticks: u64,
    trajectory: String,
    cells: usize,
    shields: u32,
    elapsed: Duration,
}

struct RecordedTick {
    input: PilotInput,
    position: [u32; 2],
}

enum Script<'a> {
    Record(&'a mut Vec<RecordedTick>),
    Replay(&'a [RecordedTick]),
}

fn clear(app: &mut App, sector: Sector, script: Script<'_>) -> GameResult<Clear> {
    verify_bindings(app, sector)?;
    let start = app.world().resource::<FixedTime>().tick();
    let mut digest = CanonicalDigest::new("night-relay.trajectory.v1");
    digest.push_u8(sector.number());
    let mut tick = |app: &mut App, input| -> GameResult<[u32; 2]> {
        let before = app.world().resource::<Round>();
        assert_eq!(before.status(), RoundStatus::Running);
        advance(app, input)?;
        let round = app.world().resource::<Round>();
        let position = round.position().to_array().map(f32::to_bits);
        digest.push_u32(position[0]);
        digest.push_u32(position[1]);
        digest.push_u32(round.shields());
        digest.push_u64(round.collected() as u64);
        Ok(position)
    };
    let count = match script {
        Script::Record(inputs) => {
            let mut record = |app: &mut App, input| -> GameResult<()> {
                let position = tick(app, input)?;
                inputs.push(RecordedTick { input, position });
                Ok(())
            };
            match sector {
                Sector::One => route::follow_points(
                    app,
                    ESCAPE_ROUTE.map(|(column, row)| at(column, row)),
                    &mut record,
                )?,
                Sector::Two => route::follow_points(app, SECOND_ESCAPE_ROUTE, &mut record)?,
            }
            inputs.len()
        }
        Script::Replay(inputs) => {
            for (index, frame) in inputs.iter().enumerate() {
                assert_eq!(
                    tick(app, frame.input)?,
                    frame.position,
                    "{sector:?} diverged at tick {}",
                    index + 1
                );
            }
            inputs.len()
        }
    };
    let ticks = app.world().resource::<FixedTime>().tick() - start;
    let round = app.world().resource::<Round>();
    assert_eq!(ticks, count as u64);
    assert_eq!(round.status(), RoundStatus::Escaped);
    assert_eq!(round.collected(), CELL_COUNT);
    assert!(round.shields() > 0);
    assert_eq!(round.elapsed, route::STEP * u32::try_from(ticks)?);
    Ok(Clear {
        ticks,
        trajectory: digest.finish_hex(),
        cells: round.collected(),
        shields: round.shields(),
        elapsed: round.elapsed,
    })
}

fn run(root: &Path, [first, second]: [Script<'_>; 2]) -> GameResult<[Clear; 2]> {
    let mut app = campaign_app(root, Campaign::default())?;
    let one = clear(&mut app, Sector::One, first)?;
    await_switch(&mut app)?;
    let two = clear(&mut app, Sector::Two, second)?;
    let progress = app.world().resource::<Campaign>().progress;
    assert_eq!(
        progress.sector_one_best_ms,
        Some(one.elapsed.as_millis() as u64)
    );
    assert_eq!(
        progress.sector_two_best_ms,
        Some(two.elapsed.as_millis() as u64)
    );
    app.finish().map_err(|_| "could not retire replay")?;
    Ok([one, two])
}

fn summary([one, two]: &[Clear; 2]) -> String {
    format!(
        "NIGHT_RELAY_HEADLESS sectors=2 clear_ms={},{} fixed_ticks={},{} cells={},{} \
         shields={},{} trajectory={},{}",
        one.elapsed.as_millis(),
        two.elapsed.as_millis(),
        one.ticks,
        two.ticks,
        one.cells,
        two.cells,
        one.shields,
        two.shields,
        one.trajectory,
        two.trajectory,
    )
}

#[test]
fn external_levels_replay_the_same_fixed_inputs_across_both_sectors() -> GameResult<()> {
    let root = stage_project()?;
    edit_sectors(root.path())?;
    let mut first = Vec::new();
    let mut second = Vec::new();
    let recorded = run(
        root.path(),
        [Script::Record(&mut first), Script::Record(&mut second)],
    )?;
    let replay = run(
        root.path(),
        [Script::Replay(&first), Script::Replay(&second)],
    )?;
    assert_eq!(recorded, replay);
    let line = summary(&replay);
    let mut fields = line.split_ascii_whitespace();
    assert_eq!(fields.next(), Some("NIGHT_RELAY_HEADLESS"));
    assert_eq!(fields.next(), Some("sectors=2"));
    for (key, expected) in [
        (
            "clear_ms",
            recorded
                .each_ref()
                .map(|c| c.elapsed.as_millis().to_string()),
        ),
        (
            "fixed_ticks",
            [first.len().to_string(), second.len().to_string()],
        ),
        ("cells", [CELL_COUNT.to_string(), CELL_COUNT.to_string()]),
        (
            "shields",
            recorded.each_ref().map(|c| c.shields.to_string()),
        ),
        (
            "trajectory",
            recorded.each_ref().map(|c| c.trajectory.clone()),
        ),
    ] {
        let field = fields.next().ok_or("missing proof field")?;
        assert_eq!(field, format!("{key}={}", expected.join(",")));
    }
    assert_eq!(fields.next(), None);
    println!("{line}");
    Ok(())
}
