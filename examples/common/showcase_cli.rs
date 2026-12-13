//! Command-line interface shared by the offscreen showcases.

use std::{env, error::Error, ffi::OsString, num::NonZeroU64, path::PathBuf};

use nara::render_core::Extent2d;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub enum Mode {
    Interactive,
    Verify { output_dir: Option<PathBuf> },
    Bench { extent: Extent2d, frames: u64 },
}

#[derive(PartialEq, Eq)]
enum HeadlessMode {
    Verify,
    Bench,
}

pub struct Arguments(env::ArgsOs);

impl Arguments {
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
    benchmarks: bool,
    extension: impl FnMut(&str, &mut Arguments) -> Result<bool>,
) -> Option<Mode> {
    match parse_args(benchmarks, extension) {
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

fn parse_args(
    benchmarks: bool,
    mut extension: impl FnMut(&str, &mut Arguments) -> Result<bool>,
) -> Result<Option<Mode>> {
    let mut args = Arguments(env::args_os());
    args.0.next(); // executable name
    let mut headless_mode = None;
    let mut output_dir = None;
    let mut frames = None;
    let mut extent = None;

    while let Some(arg) = args.0.next() {
        let flag = arg
            .to_str()
            .ok_or_else(|| format!("unknown argument {arg:?}"))?;
        match flag {
            "--help" | "-h" => return Ok(None),
            "--verify" | "--bench" if flag == "--verify" || benchmarks => {
                if headless_mode.is_some() {
                    return Err("specify a single --verify or --bench option".into());
                }
                headless_mode = Some(if flag == "--verify" {
                    HeadlessMode::Verify
                } else {
                    HeadlessMode::Bench
                });
            }
            "--output-dir" => {
                if output_dir.is_some() {
                    return Err("--output-dir may only be specified once".into());
                }
                output_dir = Some(PathBuf::from(args.value(flag)?));
            }
            "--frames" if benchmarks => {
                frames = Some(
                    args.text(flag)?
                        .parse::<NonZeroU64>()
                        .map_err(|_| "--frames requires a positive integer")?,
                );
            }
            "--resolution" if benchmarks => extent = Some(parse_extent(&args.text(flag)?)?),
            _ if extension(flag, &mut args)? => {}
            _ => return Err(format!("unknown argument {flag:?}").into()),
        }
    }

    if output_dir.is_some() && headless_mode != Some(HeadlessMode::Verify) {
        return Err("--output-dir requires --verify".into());
    }
    if (frames.is_some() || extent.is_some()) && headless_mode != Some(HeadlessMode::Bench) {
        return Err("--frames and --resolution require --bench".into());
    }
    Ok(Some(match headless_mode {
        Some(HeadlessMode::Verify) => Mode::Verify { output_dir },
        Some(HeadlessMode::Bench) => Mode::Bench {
            extent: extent.unwrap_or(Extent2d {
                width: 1920,
                height: 1080,
            }),
            frames: frames.map_or(120, NonZeroU64::get),
        },
        None => Mode::Interactive,
    }))
}

fn parse_extent(spec: &str) -> Result<Extent2d> {
    let diagnostic = "--resolution requires positive dimensions in WIDTHxHEIGHT format";
    let (width, height) = spec.split_once(['x', 'X']).ok_or(diagnostic)?;
    let width = width.parse().map_err(|_| diagnostic)?;
    let height = height.parse().map_err(|_| diagnostic)?;
    Extent2d::new(width, height).ok_or_else(|| diagnostic.into())
}
