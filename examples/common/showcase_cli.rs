//! Command-line interface shared by the offscreen showcases.

use std::{collections::HashSet, env, error::Error, ffi::OsString, num::NonZeroU32, path::PathBuf};

use nara::render_core::Extent2d;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub enum Mode {
    Interactive,
    Verify { output_dir: Option<PathBuf> },
    Bench { extent: Extent2d, frames: u32 },
}

#[derive(Default)]
pub struct Options {
    pub benchmark_warmup: Option<u64>,
    /// Scene controls apply to interactive runs and benchmarks.
    pub scene_flags: &'static [&'static str],
    /// An action that runs by itself or before an explicit headless mode.
    pub standalone_flag: Option<&'static str>,
}

pub struct Arguments<'a>(&'a mut dyn Iterator<Item = OsString>);

impl Arguments<'_> {
    pub fn unsigned(&mut self, flag: &str, diagnostic: &'static str) -> Result<u32> {
        self.text(flag)?.parse().map_err(|_| diagnostic.into())
    }

    pub fn value(&mut self, flag: &str) -> Result<OsString> {
        self.0
            .next()
            .filter(|arg| !arg.is_empty() && !arg.as_encoded_bytes().starts_with(b"-"))
            .ok_or_else(|| format!("{flag} requires a value").into())
    }

    pub fn text(&mut self, flag: &str) -> Result<String> {
        self.value(flag)?
            .into_string()
            .map_err(|_| format!("{flag} requires a UTF-8 value").into())
    }
}

pub fn parse(
    help: &str,
    options: Options,
    extension: impl FnMut(&str, &mut Arguments<'_>) -> Result<()>,
) -> Option<Mode> {
    match parse_args(env::args_os().skip(1), options, extension) {
        Ok(Some(mode)) => Some(mode),
        Ok(None) => {
            println!("{help}");
            None
        }
        Err(error) => {
            eprintln!("{error}\n\n{help}");
            std::process::exit(2);
        }
    }
}

pub(crate) fn parse_args(
    mut arguments: impl Iterator<Item = OsString>,
    options: Options,
    mut extension: impl FnMut(&str, &mut Arguments<'_>) -> Result<()>,
) -> Result<Option<Mode>> {
    let mut args = Arguments(&mut arguments);
    let mut seen = HashSet::new();
    let mut scene_flag = None;
    let mut output_dir = None;
    let mut frames = None;
    let mut extent = None;

    while let Some(arg) = args.0.next() {
        let flag = arg
            .into_string()
            .map_err(|arg| format!("unknown argument {arg:?}"))?;
        if seen.contains(&flag) {
            return Err(format!("{flag} may only be specified once").into());
        }
        match flag.as_str() {
            "--help" | "-h" => return Ok(None),
            "--verify" => {}
            "--bench" if options.benchmark_warmup.is_some() => {}
            "--output-dir" => output_dir = Some(PathBuf::from(args.value(&flag)?)),
            "--frames" if options.benchmark_warmup.is_some() => {
                let diagnostic = "--frames requires a positive 32-bit integer";
                frames =
                    Some(NonZeroU32::new(args.unsigned(&flag, diagnostic)?).ok_or(diagnostic)?);
            }
            "--resolution" if options.benchmark_warmup.is_some() => {
                extent = Some(parse_extent(&args.text(&flag)?)?);
            }
            flag if options.scene_flags.contains(&flag) => {
                extension(flag, &mut args)?;
                scene_flag = Some(flag.to_owned());
            }
            flag if options.standalone_flag == Some(flag) => extension(flag, &mut args)?,
            _ => return Err(format!("unknown argument {flag:?}").into()),
        }
        seen.insert(flag);
    }

    let verify = seen.contains("--verify");
    let bench = seen.contains("--bench");
    if verify && bench {
        return Err("--verify and --bench are mutually exclusive".into());
    }
    if output_dir.is_some() && !verify {
        return Err("--output-dir requires --verify".into());
    }
    if (frames.is_some() || extent.is_some()) && !bench {
        return Err("--frames and --resolution require --bench".into());
    }
    if let Some(flag) = scene_flag {
        if verify {
            return Err(format!("{flag} cannot be combined with --verify").into());
        }
        if let Some(action) = options
            .standalone_flag
            .filter(|action| seen.contains(*action) && !bench)
        {
            return Err(format!("{flag} requires --bench when combined with {action}").into());
        }
    }
    if verify {
        return Ok(Some(Mode::Verify { output_dir }));
    }
    if let Some(warmup) = options.benchmark_warmup.filter(|_| bench) {
        let frames = frames.map_or(120, NonZeroU32::get);
        benchmark_frame_count(warmup, frames)?;
        return Ok(Some(Mode::Bench {
            extent: extent.unwrap_or(Extent2d {
                width: 1920,
                height: 1080,
            }),
            frames,
        }));
    }
    Ok(Some(Mode::Interactive))
}

pub fn benchmark_frame_count(warmup: u64, measured: u32) -> std::result::Result<u64, &'static str> {
    u32::try_from(warmup)
        .ok()
        .and_then(|warmup| warmup.checked_add(measured))
        .map(u64::from)
        .ok_or("--frames plus warmup exceeds the 32-bit frame count")
}

fn parse_extent(spec: &str) -> Result<Extent2d> {
    let diagnostic = "--resolution requires positive dimensions in WIDTHxHEIGHT format";
    let (width, height) = spec.split_once(['x', 'X']).ok_or(diagnostic)?;
    let width = width.parse().map_err(|_| diagnostic)?;
    let height = height.parse().map_err(|_| diagnostic)?;
    Extent2d::new(width, height).ok_or_else(|| diagnostic.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str], benchmark_warmup: Option<u64>) -> Result<Option<Mode>> {
        parse_args(
            words.iter().map(OsString::from),
            Options {
                benchmark_warmup,
                scene_flags: &["--style", "--split"],
                standalone_flag: Some("--export-tree-glb"),
            },
            |flag, args| {
                if flag != "--split" {
                    args.value(flag)?;
                }
                Ok(())
            },
        )
    }

    #[test]
    fn accepts_interactive_verify_and_bench_options() {
        assert!(matches!(
            args(&["--style", "cel"], None).unwrap(),
            Some(Mode::Interactive)
        ));
        assert!(args(&["--help"], None).unwrap().is_none());
        assert!(matches!(
            args(&["--verify", "--export-tree-glb", "tree.glb", "--output-dir", "shots"], None).unwrap(),
            Some(Mode::Verify { output_dir: Some(path) }) if path == std::path::Path::new("shots")
        ));
        assert!(matches!(
            args(
                &[
                    "--frames",
                    "4",
                    "--resolution",
                    "320x180",
                    "--bench",
                    "--split"
                ],
                Some(12)
            )
            .unwrap(),
            Some(Mode::Bench {
                extent: Extent2d {
                    width: 320,
                    height: 180
                },
                frames: 4
            })
        ));
    }

    #[test]
    fn rejects_ambiguous_modes_and_option_values() {
        let cases: &[(&[&str], &str)] = &[
            (&["--verify", "--bench"], "mutually exclusive"),
            (&["--verify", "--verify"], "only be specified once"),
            (
                &["--verify", "--style", "cel"],
                "cannot be combined with --verify",
            ),
            (&["--verify", "--frames", "4"], "require --bench"),
            (&["--output-dir", "shots", "--bench"], "requires --verify"),
            (
                &["--export-tree-glb", "tree.glb", "--split"],
                "requires --bench",
            ),
            (&["--bench", "--frames", "0"], "positive 32-bit integer"),
            (&["--bench", "--resolution", "320x0"], "positive dimensions"),
            (&["--style", "--verify"], "requires a value"),
            (&["--out-dir", "shots"], "unknown argument"),
        ];
        for (words, diagnostic) in cases {
            let error = args(words, Some(12)).err().expect("invalid option");
            assert!(error.to_string().contains(diagnostic), "{words:?}: {error}");
        }
        assert!(args(&["--bench"], None).is_err());
    }

    #[test]
    fn rejects_duplicate_single_value_options() {
        for (flag, value) in [
            ("--frames", "4"),
            ("--resolution", "320x180"),
            ("--output-dir", "shots"),
            ("--style", "cel"),
            ("--export-tree-glb", "tree.glb"),
        ] {
            let error = args(&[flag, value, flag, value], Some(12))
                .err()
                .expect("duplicate option");
            assert_eq!(
                error.to_string(),
                format!("{flag} may only be specified once")
            );
        }
    }

    #[test]
    fn rejects_overflow_before_launching_a_benchmark() {
        let maximum = u32::MAX.to_string();
        let error = args(&["--bench", "--frames", &maximum], Some(12))
            .err()
            .expect("overflow");
        assert_eq!(
            error.to_string(),
            "--frames plus warmup exceeds the 32-bit frame count"
        );
        assert_eq!(
            benchmark_frame_count(12, u32::MAX - 12),
            Ok(u64::from(u32::MAX))
        );
    }
}
