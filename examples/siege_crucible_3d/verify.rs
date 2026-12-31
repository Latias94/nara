use super::*;
use nara::render_wgpu::OffscreenRunner;
use showcase_capture::{capture_shot, prepare_output_dir};
use std::{path::Path, time::Duration};

fn check_decisions(duel: &Match, breached: bool) {
    let decisions = duel
        .receiver()
        .resource::<nara::ai::AiObserveSnapshotSource>()
        .decision(None, Some(UNITS));
    assert_eq!(decisions.entries.len(), UNITS);
    let mut scores = Vec::new();
    for (agent, entry) in decisions.entries {
        let expected = if !breached {
            0
        } else if agent <= ATTACKERS as u64 {
            1
        } else {
            2
        };
        assert_eq!(entry.channel, 0);
        assert_eq!(entry.action_id, Some(expected), "agent {agent}");
        if let Some(score) = entry.score {
            assert!(score.is_finite() && score > 0.);
            scores.push(score);
        }
    }
    assert!(scores.iter().any(|&score| score < 1.));
    assert!(scores.iter().any(|&score| score != scores[0]));
    println!(
        "breached={breached} scored_orders={} first_score={:.3}",
        scores.len(),
        scores[0]
    );
}

fn check_audio(duel: &Match, impacts: u32) {
    use sound::Cue;
    let ledger = &duel.sound.ledger;
    let mut starts = 0;
    for tick in 1..=duel.game().tick {
        let count = ledger.physical_starts(Cue::Impact.key(tick));
        assert!(count <= 1);
        starts += count;
        assert_eq!(
            ledger.physical_starts(Cue::Horn.key(tick)),
            u32::from(tick == duel.game().breach)
        );
    }
    assert_eq!(starts, impacts);
    assert_eq!(ledger.snapshot().admissions, u64::from(impacts) + 1);
    assert_eq!(ledger.snapshot().duplicate_starts, 0);
    assert_eq!(ledger.snapshot().pending, 0);
    println!("impact_starts={starts} horn_starts=1 duplicate_starts=0");
}

fn check(duel: &Match, stage: &str) {
    let [a, b] = duel.digests.map(digest);
    let s = duel.reference();
    println!(
        "{stage} tick={} confirmed={} digest_a={a:016X} digest_b={b:016X} rollback_count={} in_flight={} smoothing={:.4} gate_breached={} route={} units={} crossed={} audio_admissions={} replayed_cues={} duplicate_audio_starts={}",
        s.tick,
        duel.confirmed,
        duel.rewinds,
        duel.in_flight(),
        duel.offset,
        s.breach > 0,
        s.route,
        s.active,
        s.crossed,
        duel.sound.ledger.snapshot().admissions,
        duel.sound.replayed_cues,
        duel.sound.ledger.snapshot().duplicate_starts
    );
    assert!(duel.confirmed > 0);
    assert_eq!(duel.digests[0], duel.digests[1]);
    assert_eq!(duel.sound.ledger.snapshot().duplicate_starts, 0);
    if duel.lag_ms == 0 {
        assert_eq!(duel.confirmed, s.tick);
        assert!(s == duel.game());
    }
}
pub fn verify(dir: Option<&Path>) -> DemoResult {
    let dir = prepare_output_dir(dir)?;
    let (gpu, mut config) = showcase_verify::request_offscreen()?;
    config.warmup_frames = 1;
    config.assert_zero_steady_allocations = true;
    println!("adapter={}", gpu.adapter().get_info().name);
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    configure(builder.app_mut(), target)?;
    builder.app_mut().world_mut()?.resource_mut::<View>().script = true;
    let mut runner = builder.start()?;
    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut images = vec![];
    let mut shot = |runner: &mut OffscreenRunner, name: &str, dt: Duration| -> DemoResult {
        let rgba = capture_shot(runner, EXTENT, 0, dt, dir.as_deref(), name)?;
        for previous in &images {
            let previous: &Vec<u8> = previous;
            assert!(
                rgba.iter()
                    .zip(previous)
                    .filter(|(x, y)| x.abs_diff(**y) > 12)
                    .count()
                    > 30000
            );
        }
        images.push(rgba);
        check(runner.runtime().world().non_send::<Match>(), name);
        Ok(())
    };
    for _ in 0..36 {
        runner.runtime_mut().drive(step)?;
    }
    runner.step_frames(1, Duration::ZERO)?;
    shot(&mut runner, "siege_split_sync.png", step)?;
    let duel = runner.runtime().world().non_send::<Match>();
    assert_eq!(duel.rewinds, 0);
    check_decisions(duel, false);
    assert_eq!(duel.game().stats()[0], 100);
    assert!(!duel.game().route);
    assert!(
        duel.game().poses[..ATTACKERS]
            .iter()
            .all(|p| p.translation.z < 0.)
    );
    let mut captured = false;
    let mut frozen = false;
    let mut predicted = false;
    for i in 0..110 {
        runner.runtime_mut().apply_command(move |w: &mut World| {
            w.non_send_mut::<Match>().lag_ms = 140;
            *w.resource_mut::<Orders>() = Orders {
                drive: match i {
                    0..=12 | 31..=36 => Vec2::X,
                    13..=25 | 37..=43 => Vec2::NEG_X,
                    _ => Vec2::ZERO,
                },
                fire: i == 0,
                strike: false,
            };
        })?;
        runner.runtime_mut().drive(step)?;
        let duel = runner.runtime().world().non_send::<Match>();
        let s = duel.reference();
        frozen |= s.frozen;
        predicted |= s.poses[HERO] != duel.game().poses[HERO];
        if !captured && duel.offset > 0.02 && duel.rewinds > 0 && i < 27 {
            assert!(duel.in_flight() > 0);
            shot(&mut runner, "siege_lag_rollback.png", Duration::ZERO)?;
            captured = true;
        }
    }
    shot(&mut runner, "siege_breach_reroute.png", step)?;
    let duel = runner.runtime().world().non_send::<Match>();
    check_decisions(duel, true);
    assert!(captured && predicted && frozen && duel.rewinds > 0);
    for s in [duel.reference(), duel.game()] {
        assert!(s.breach > 0 && s.route && s.crossed >= 6);
        assert!(s.arrows.iter().any(|(p, v)| p.z < 0. && v.y > 0.));
        assert_eq!(s.stats()[0], 0);
        assert_eq!(s.active, UNITS);
        assert!(s.poses[SLAB..].iter().any(|p| p.translation.z.abs() > 1.));
    }
    runner.runtime_mut().apply_command(|w: &mut World| {
        w.non_send_mut::<Match>().lag_ms = 0;
        w.resource_mut::<View>().map = true;
    })?;
    runner.warm_up_again(1);
    runner.step_frames(1, Duration::ZERO)?;
    for _ in 0..15 {
        runner.runtime_mut().drive(step)?;
    }
    shot(&mut runner, "siege_overview_tactical.png", step)?;
    let duel = runner.runtime().world().non_send::<Match>();
    assert_eq!(duel.in_flight(), 0);
    assert_eq!(duel.sound.settled, 1);
    assert!(duel.sound.replayed_cues >= 2);
    check_audio(duel, 1);
    assert!(!duel.reference().arrows.is_empty());
    runner.finish()?;
    verify_melee()
}

#[test]
fn hammer_rollbacks_preserve_squad_decisions_and_audio() -> DemoResult {
    verify_melee()
}

fn verify_melee() -> DemoResult {
    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut melee_app = App::new();
    melee_app.add_plugins(DefaultPlugins::headless())?;
    sound::install(melee_app.world_mut()?)?;
    melee_app.world_mut()?.insert_non_send(Match::new()?);
    melee_app
        .init_resource::<Orders>()?
        .add_systems(FixedUpdate, tick.in_set(FixedUpdateSet::Simulate))?;
    melee_app.world_mut()?.non_send_mut::<Match>().lag_ms = 140;
    let mut frozen_ticks = 0u32;
    for i in 0..105 {
        melee_app.world_mut()?.resource_mut::<Orders>().strike = i < 100 && i % 25 == 1;
        melee_app.update_with_delta(step)?;
        let melee = melee_app.world().non_send::<Match>();
        if melee.reference().frozen {
            frozen_ticks += 1;
        }
        if i == 22 {
            assert_eq!(melee.reference().stats(), [75, 90, 100]);
            check_decisions(melee, false);
        }
    }
    melee_app.world_mut()?.non_send_mut::<Match>().lag_ms = 0;
    melee_app.update_with_delta(step)?;
    melee_app.update_with_delta(step)?;
    let melee = melee_app.world().non_send::<Match>();
    check(melee, "hammer_drained");
    assert!(
        frozen_ticks >= 4,
        "expected real ActorClock hitstop freeze ticks, got {frozen_ticks}"
    );
    assert_eq!(melee.game().stats(), [0, 60, 100]);
    check_decisions(melee, true);
    check_audio(melee, 4);
    assert_eq!(melee.sound.settled, 1);
    Ok(())
}
