//! Headless flags shared between the benchmark and the fixed verification matrix.

use std::{ffi::OsString, path::PathBuf};

use crate::{
    DemoResult, HELP, ShowcaseQuality,
    showcase_cli::{self, Arguments, Mode, Options},
};

pub struct Experiment {
    pub report: Option<PathBuf>,
    remaining: Option<Vec<OsString>>,
}

impl Experiment {
    pub fn mode(
        &self,
        options: Options,
        extension: impl FnMut(&str, &mut Arguments<'_>) -> DemoResult<()>,
    ) -> Option<Mode> {
        let Some(args) = &self.remaining else {
            return showcase_cli::parse(HELP, options, extension);
        };
        match showcase_cli::parse_args(args.iter().cloned(), options, extension) {
            Ok(Some(mode)) => Some(mode),
            Ok(None) => {
                println!("{HELP}");
                None
            }
            Err(error) => {
                eprintln!("{error}\n\n{HELP}");
                std::process::exit(2);
            }
        }
    }
}

// The shared parser permits scene flags only for interactive and benchmark runs.
// Extract these headless-only flags first, preserving its duplicate and mode checks.
pub fn parse(args: Vec<OsString>, quality: &mut ShowcaseQuality) -> DemoResult<Experiment> {
    let mut remaining = Vec::new();
    let mut report = None;
    let mut ablate = false;
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        if flag != "--json-report" && flag != "--ab-disable" {
            remaining.push(flag);
            continue;
        }
        let value = args
            .next()
            .filter(|v| !v.is_empty() && !v.as_encoded_bytes().starts_with(b"-"))
            .ok_or_else(|| format!("{} requires a value", flag.to_string_lossy()))?;
        if flag == "--json-report" {
            if report.replace(PathBuf::from(value)).is_some() {
                return Err("--json-report may only be specified once".into());
            }
            continue;
        }
        ablate = true;
        for token in value
            .to_str()
            .ok_or("--ab-disable requires UTF-8")?
            .split(',')
        {
            match token.trim() {
                "clouds" => quality.skip_clouds = true,
                "water" => quality.skip_water = true,
                "reflection" => quality.skip_reflection = true,
                "shadows" => quality.skip_shadows = true,
                "tree-shadows" => quality.skip_tree_shadows = true,
                "post" => quality.skip_post = true,
                other => return Err(format!("unknown --ab-disable target {other:?}").into()),
            }
        }
    }
    let extended = ablate || report.is_some();
    if extended
        && !remaining
            .iter()
            .any(|arg| arg == "--verify" || arg == "--bench" || arg == "--help" || arg == "-h")
    {
        return Err("--json-report and --ab-disable require --bench or --verify".into());
    }
    Ok(Experiment {
        report,
        remaining: extended.then_some(remaining),
    })
}

impl ShowcaseQuality {
    pub fn ablations(self) -> Vec<&'static str> {
        [
            (self.skip_clouds, "clouds"),
            (self.skip_water, "water"),
            (self.skip_shadows, "shadows"),
            (self.skip_post, "post"),
            (self.skip_grass, "grass"),
            (self.skip_forest, "forest"),
            (self.skip_tree_shadows, "tree-shadows"),
            (self.skip_gi, "gi"),
            (self.skip_fog, "fog"),
            (self.skip_cloud_deck, "cloud-deck"),
            (self.skip_hero_clouds, "hero-clouds"),
            (self.skip_godrays, "godrays"),
            (self.skip_froxel_fog, "froxel-fog"),
            (self.skip_particles, "particles"),
            (self.skip_reflection, "reflection"),
        ]
        .into_iter()
        .filter_map(|(skip, name)| skip.then_some(name))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(line: &str, quality: &mut ShowcaseQuality) -> DemoResult<Experiment> {
        parse(
            line.split_whitespace().map(OsString::from).collect(),
            quality,
        )
    }

    #[test]
    fn repeated_lists_preserve_shared_mode_and_output_options() {
        let mut quality = ShowcaseQuality::default();
        let args = flags("--ab-disable post,water --bench --frames 30 --ab-disable clouds,shadows,water --json-report run.json", &mut quality).unwrap();
        assert_eq!(quality.ablations(), ["clouds", "water", "shadows", "post"]);
        assert_eq!(
            args.report.as_deref(),
            Some(std::path::Path::new("run.json"))
        );
        let options = Options {
            benchmark_warmup: Some(16),
            ..Default::default()
        };
        assert!(matches!(
            args.mode(options, |_, _| unreachable!()),
            Some(Mode::Bench { frames: 30, .. })
        ));
        let verify = flags(
            "--verify --json-report out.json --output-dir shots",
            &mut quality,
        )
        .unwrap();
        assert!(
            matches!(verify.mode(Options::default(), |_,_| unreachable!()), Some(Mode::Verify { output_dir: Some(dir) }) if dir == std::path::Path::new("shots"))
        );
    }

    #[test]
    fn narrow_ablations_keep_water_and_scene_shadows() -> DemoResult<()> {
        let mut skipped = ShowcaseQuality::default();
        skipped.apply_skip("tree-shadows,reflection")?;
        assert_eq!(skipped.ablations(), ["tree-shadows", "reflection"]);
        for mode in ["--bench", "--verify"] {
            let mut quality = ShowcaseQuality::default();
            flags(
                &format!("{mode} --ab-disable reflection,tree-shadows"),
                &mut quality,
            )?;
            assert_eq!(quality.ablations(), skipped.ablations());
        }
        Ok(())
    }

    #[test]
    fn closeup_sync_respects_post_cloud_and_shadow_ablations() -> DemoResult<()> {
        use crate::{atmosphere, cameras, seasons::SeasonController, world_layout::CameraShotKind};
        use nara::prelude::*;

        let mut quality = ShowcaseQuality::default();
        flags("--verify --ab-disable post,clouds,shadows", &mut quality)?;
        let mut world = World::new();
        world.insert_resource(quality);
        let ctrl = SeasonController {
            active_shot: CameraShotKind::IntimateCloseup,
            ..Default::default()
        };
        let climate = ctrl.climate();
        atmosphere::spawn_atmosphere_and_gi(&mut world, &climate)?;
        let camera = cameras::spawn_cameras(&mut world, RenderTarget::PrimaryWindow, &ctrl);
        atmosphere::install_camera_effects(&mut world, camera);
        atmosphere::sync_atmosphere_and_gi(&mut world, &ctrl, &climate, 0.0, true, true, true);
        cameras::sync_cameras(&mut world, &ctrl, true);
        assert!(!world.get::<TaaSettings>(camera).unwrap().enabled);
        assert!(!world.get::<TemporalJitter3d>(camera).unwrap().enabled);
        assert!(!world.get::<BloomSettings>(camera).unwrap().enabled);
        assert!(!world.get::<ColorGradingSettings>(camera).unwrap().enabled);
        assert!(!world.get::<PainterlySettings3d>(camera).unwrap().enabled);
        assert!(!world.get::<InkCreaseSettings3d>(camera).unwrap().enabled);
        assert!(!world.get::<DepthOfFieldSettings>(camera).unwrap().enabled);
        assert!(!world.get::<SscsSettings>(camera).unwrap().enabled);
        assert!(
            !world
                .query::<&DirectionalLight>()
                .single(&world)?
                .shadows_enabled
        );
        assert!(!world.query::<&VolumetricClouds3d>().single(&world)?.enabled);
        assert!(
            world
                .query::<&HeroCloudVolume3d>()
                .iter(&world)
                .all(|cloud| !cloud.enabled)
        );
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_incomplete_experiments() {
        for line in [
            "--bench --ab-disable water,",
            "--ab-disable fog --verify",
            "--json-report x",
            "--verify --json-report --bench",
            "--bench --json-report a --json-report b",
            "--verify --ab-disable",
        ] {
            assert!(
                flags(line, &mut ShowcaseQuality::default()).is_err(),
                "{line}"
            );
        }
    }
}
