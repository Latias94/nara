use std::{error::Error, time::Duration};

use nara::prelude::{App, FixedTime, Vec2};

use crate::{Failure, PilotInput, Round, RoundStatus, RunRules, arena::CELL_COUNT};

type RouteResult<T> = Result<T, Box<dyn Error>>;
pub(crate) const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const START: Vec2 = at(2, 2);

pub(crate) const ESCAPE_ROUTE: [(usize, usize); 16] = [
    (2, 5),
    (8, 5),
    (8, 2),
    (9, 2),
    (8, 2),
    (8, 4),
    (17, 4),
    (17, 2),
    (17, 4),
    (19, 4),
    (19, 9),
    (3, 9),
    (3, 8),
    (3, 9),
    (17, 9),
    (17, 8),
];

#[cfg(any(feature = "desktop", test))]
pub(crate) const SECOND_ESCAPE_ROUTE: [Vec2; 9] = [
    Vec2::new(-96.0, -96.0),
    Vec2::new(-96.0, -64.0),
    Vec2::new(256.0, -64.0),
    Vec2::new(280.0, -64.0),
    Vec2::new(280.0, 112.0),
    Vec2::new(160.0, 112.0),
    Vec2::new(160.0, 96.0),
    Vec2::new(160.0, 112.0),
    Vec2::new(-256.0, 112.0),
];

pub(crate) const fn at(column: usize, row: usize) -> Vec2 {
    Vec2::new((column as f32 - 10.0) * 32.0, (5.0 - row as f32) * 32.0)
}

pub(crate) fn exercise_round(
    app: &mut App,
    mut advance: impl FnMut(&mut App, PilotInput) -> RouteResult<()>,
) -> RouteResult<(u32, Round)> {
    restart(app, &mut advance)?;
    for _ in 0..40 {
        drive(app, Vec2::NEG_X, &mut advance)?;
    }
    let round = app.world().resource::<Round>();
    let contacts = round.wall_contacts();
    if contacts == 0 || round.position().x < at(1, 2).x - 6.1 {
        return Err("the west wall did not stop the pilot".into());
    }

    restart(app, &mut advance)?;
    follow(app, &[(2, 5), (8, 5), (8, 3), (11, 3)], &mut advance)?;
    for _ in 0..600 {
        if app.world().resource::<Round>().status() != RoundStatus::Running {
            break;
        }
        drive(app, Vec2::ZERO, &mut advance)?;
    }
    if app.world().resource::<Round>().status() != RoundStatus::Failed(Failure::ShieldDepleted) {
        return Err("the patrol did not deplete the pilot's shields".into());
    }

    restart(app, &mut advance)?;
    follow(app, &ESCAPE_ROUTE, &mut advance)?;
    let round = app.world().resource::<Round>();
    if round.status() != RoundStatus::Escaped || round.collected() != CELL_COUNT {
        return Err("the pilot could not power the gate and escape".into());
    }
    Ok((contacts, round.clone()))
}

pub(crate) fn restart(
    app: &mut App,
    advance: &mut impl FnMut(&mut App, PilotInput) -> RouteResult<()>,
) -> RouteResult<()> {
    advance(
        app,
        PilotInput {
            movement: Vec2::ZERO,
            restart: true,
        },
    )?;
    let round = app.world().resource::<Round>();
    if round.status() != RoundStatus::Running
        || round.position() != START
        || round.collected() != 0
        || !round.elapsed.is_zero()
    {
        return Err("restart did not restore the starting round".into());
    }
    Ok(())
}

#[cfg(feature = "source")]
pub(crate) fn step(app: &mut App, input: PilotInput) -> RouteResult<()> {
    *app.world_mut()?.resource_mut::<PilotInput>() = input;
    app.step_fixed(STEP)?;
    Ok(())
}

fn drive(
    app: &mut App,
    movement: Vec2,
    advance: &mut impl FnMut(&mut App, PilotInput) -> RouteResult<()>,
) -> RouteResult<()> {
    advance(
        app,
        PilotInput {
            movement,
            restart: false,
        },
    )
}

fn follow(
    app: &mut App,
    route: &[(usize, usize)],
    advance: &mut impl FnMut(&mut App, PilotInput) -> RouteResult<()>,
) -> RouteResult<()> {
    follow_points(
        app,
        route.iter().map(|&(column, row)| at(column, row)),
        advance,
    )
}

pub(crate) fn follow_points(
    app: &mut App,
    route: impl IntoIterator<Item = Vec2>,
    advance: &mut impl FnMut(&mut App, PilotInput) -> RouteResult<()>,
) -> RouteResult<()> {
    let stride = RunRules::default().move_speed * STEP.as_secs_f32();
    for target in route {
        for _ in 0..240 {
            let round = app.world().resource::<Round>();
            if round.status() == RoundStatus::Escaped || round.position().distance(target) < 0.1 {
                break;
            }
            let movement = (target - round.position()) / stride;
            drive(app, movement, advance)?;
        }
        let round = app.world().resource::<Round>();
        if round.status() != RoundStatus::Escaped && round.position().distance(target) >= 0.1 {
            return Err(format!("the pilot did not reach arena waypoint {target:?}").into());
        }
    }
    Ok(())
}
