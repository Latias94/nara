use super::*;
use nara::render_wgpu::OffscreenRunner;
use showcase_capture::{capture_shot, prepare_output_dir};
use std::{path::Path, time::Duration};

fn check(duel: &Match, stage: &str) {
    let [a, b] = duel.digests.map(digest);
    let s = duel.reference();
    println!(
        "{stage} tick={} confirmed={} digest_a={a:016X} digest_b={b:016X} rollback_count={} in_flight={} smoothing={:.4} gate_breached={} route={} units={} crossed={} audio_starts={} replayed_cues={} duplicate_audio_starts={}",
        s.tick,
        duel.confirmed,
        duel.rewinds,
        duel.in_flight(),
        duel.offset,
        s.breach > 0,
        s.route,
        s.active,
        s.crossed,
        duel.sound.voices.starts.len(),
        duel.sound.replayed_cues,
        duel.sound.voices.duplicates
    );
    assert!(duel.confirmed > 0);
    assert_eq!(duel.digests[0], duel.digests[1]);
    assert_eq!(duel.sound.voices.duplicates, 0);
    if duel.lag_ms == 0 {
        assert_eq!(duel.confirmed, s.tick);
        assert!(s == duel.game());
    }
}
pub fn verify(dir: Option<&Path>) -> DemoResult {
    let dir = prepare_output_dir(dir)?;
    let (gpu, config) = showcase_verify::request_offscreen()?;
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
    shot(&mut runner, "siege_split_sync.png", step)?;
    let duel = runner.runtime().world().non_send::<Match>();
    assert_eq!(duel.rewinds, 0);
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
    for _ in 0..15 {
        runner.runtime_mut().drive(step)?;
    }
    shot(&mut runner, "siege_overview_tactical.png", step)?;
    let duel = runner.runtime().world().non_send::<Match>();
    assert_eq!(duel.in_flight(), 0);
    assert_eq!(duel.sound.settled, 1);
    assert!(duel.sound.replayed_cues >= 2);
    assert!(
        duel.sound
            .voices
            .starts
            .contains(&(duel.reference().breach, 1))
    );
    assert_eq!(duel.sound.voices.starts.len(), 2);
    assert_eq!(
        duel.sound.observed_playback_starts,
        duel.sound.voices.starts
    );
    assert_eq!(duel.sound.observed_playback_duplicates, 0);
    assert_eq!(duel.sound.playback_errors, 0);
    assert!(!duel.reference().arrows.is_empty());
    runner.finish()?;
    // Independently exercise the melee window, its hitstop, repeated tag
    // transitions, and real AudioPlayback execution on a fresh match.
    let mut melee_app = App::new();
    melee_app.add_plugins(DefaultPlugins::headless())?;
    sound::install(melee_app.world_mut()?)?;
    melee_app.world_mut()?.insert_non_send(Match::new()?);
    melee_app.add_systems(Update, (sound::play, sound::observe).chain())?;
    melee_app.world_mut()?.non_send_mut::<Match>().lag_ms = 140;
    let mut frozen_ticks = 0u32;
    for i in 0..105 {
        melee_app
            .world_mut()?
            .non_send_mut::<Match>()
            .advance(Orders {
                strike: i < 100 && i % 25 == 1,
                ..Default::default()
            })?;
        melee_app.update_with_delta(step)?;
        let melee = melee_app.world().non_send::<Match>();
        if melee.reference().frozen {
            frozen_ticks += 1;
        }
        if i == 22 {
            assert_eq!(melee.reference().stats(), [75, 90, 100]);
        }
    }
    melee_app.world_mut()?.non_send_mut::<Match>().lag_ms = 0;
    melee_app
        .world_mut()?
        .non_send_mut::<Match>()
        .advance(Orders::default())?;
    melee_app.update_with_delta(step)?;
    melee_app.update_with_delta(step)?;
    let melee = melee_app.world().non_send::<Match>();
    check(melee, "hammer_drained");
    assert!(
        frozen_ticks >= 4,
        "expected real ActorClock hitstop freeze ticks, got {frozen_ticks}"
    );
    assert_eq!(melee.game().stats(), [0, 60, 100]);
    assert_eq!(melee.sound.voices.starts.len(), 5);
    assert_eq!(
        melee.sound.observed_playback_starts,
        melee.sound.voices.starts
    );
    assert_eq!(melee.sound.observed_playback_duplicates, 0);
    assert_eq!(melee.sound.playback_errors, 0);
    assert_eq!(melee.sound.settled, 1);
    Ok(())
}
