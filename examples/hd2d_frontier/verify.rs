use super::*;
use nara::render_wgpu::OffscreenRunner;
use showcase_capture::{capture_shot, prepare_output_dir};
use std::path::Path;

fn change(runner: &mut OffscreenRunner, f: impl FnOnce(&mut World) -> Demo) -> Demo {
    let r = runner
        .runtime_mut()
        .with_driver_scope(|s| s.with_world_mut(f))?;
    if let Some(fault) = r.post_operation_fault {
        return Err(format!("driver: {fault:?}").into());
    }
    r.output
}

fn pixels(frame: &[u8]) -> &[[u8; 4]] {
    frame.as_chunks::<4>().0
}

fn changed(a: &[u8], b: &[u8]) -> usize {
    pixels(a)
        .iter()
        .zip(pixels(b))
        .filter(|(x, y)| (0..3).any(|c| x[c].abs_diff(y[c]) > 20))
        .count()
}

pub fn run(dir: Option<&Path>) -> Demo {
    let dir = prepare_output_dir(dir)?;
    let output = dir.as_deref();
    let (gpu, config) = showcase_verify::request_offscreen()?;
    println!("adapter={}", gpu.adapter().get_info().name);
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(gpu, app, SIZE, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    configure(builder.app_mut(), target)?;
    let mut runner = builder.start()?;
    let shot = |r: &mut OffscreenRunner, name: &str| {
        let rgba = capture_shot(r, SIZE, 10, FixedTime::DEFAULT_TIMESTEP, output, name)?;
        println!("{name} 1280x720 non-blank");
        Ok::<_, Box<dyn std::error::Error>>(rgba)
    };
    let dusk = shot(&mut runner, "hd2d_outpost_dusk.png")?;
    change(&mut runner, |w| {
        w.insert_resource(Journey::at(Shot::Gate));
        Ok(())
    })?;
    let gate = shot(&mut runner, "hd2d_silhouette_cutaway.png")?;
    let world = runner.runtime().world();
    assert!(world.resource::<ViewOcclusionFades3d>().has_any_fades());
    // A fifth, unsaved negative control isolates the silhouette from the camera change.
    change(&mut runner, |w| {
        w.resource_mut::<Journey>().outline = false;
        Ok(())
    })?;
    let plain = capture_shot(&mut runner, SIZE, 0, Default::default(), None, "no outline")?;
    let rim = pixels(&gate)
        .iter()
        .zip(pixels(&plain))
        .enumerate()
        .filter(|(i, (a, b))| {
            (520..760).contains(&(i % 1280))
                && (210..550).contains(&(i / 1280))
                && a[1].saturating_sub(b[1]) > 28
                && a[2].saturating_sub(b[2]) > 28
        })
        .count();
    change(&mut runner, |w| {
        w.insert_resource(Journey::at(Shot::Noon));
        Ok(())
    })?;
    let noon = shot(&mut runner, "hd2d_noon_sharp.png")?;
    let daylight = changed(&dusk, &noon);
    let cutaway = changed(&dusk, &gate);
    println!("changed pixels: dusk/noon={daylight} dusk/cutaway={cutaway} cyan rim={rim}");
    change(&mut runner, |w| {
        let mut j = Journey::at(Shot::Dusk);
        j.pos = actors::KEEPER + Vec3::new(1.42, 0., 0.51);
        j.facing = Vec3::NEG_X;
        w.insert_resource(j);
        let mut story = w.resource_mut::<story::Story>();
        assert_eq!(story.state(), &QuestState::Inactive);
        story.talk(false, None)?;
        assert!(matches!(story.state(), QuestState::Active { .. }));
        Ok(())
    })?;
    // Let the same reveal clock used in interactive play reach the end of the prompt.
    let tick = std::time::Duration::from_millis(100);
    for _ in 0..24 {
        runner.runtime_mut().drive(tick)?;
    }
    let talk = shot(&mut runner, "hd2d_dialogue_active.png")?;
    // Reject a panel that still contains the short template placeholders.
    for y in [612, 650] {
        let rows = talk.as_chunks::<{ 1280 * 4 }>().0;
        let ink = rows[y..y + 24]
            .iter()
            .flat_map(|row| pixels(&row[330 * 4..810 * 4]))
            .filter(|px| px[1] > 184 && px[2] > 160)
            .count();
        assert!(ink > 280, "missing dialogue text at {y}");
    }
    change(&mut runner, |w| {
        let mut s = w.resource_mut::<story::Story>();
        let mut river = s.clone();
        river.talk(false, Some(1))?;
        assert_eq!(river.state(), &QuestState::Completed);
        println!("quest: Inactive -> Active -> Completed (river)");
        s.talk(false, Some(0))?;
        assert!(matches!(s.state(), QuestState::Active { .. }));
        s.close();
        s.talk(true, None)?;
        assert_eq!(s.state(), &QuestState::Completed);
        println!("quest: Inactive -> Active -> Completed (guard)");
        Ok(())
    })?;
    runner.finish()?;
    assert!(daylight > 100_000 && cutaway > 100_000 && changed(&dusk, &talk) > 100_000);
    assert!(rim > 50, "occluded outline was not visible");
    Ok(())
}
