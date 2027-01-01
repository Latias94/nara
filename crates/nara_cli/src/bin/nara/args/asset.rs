use super::{Command, ParseError, absolute};
#[cfg(feature = "delivery")]
use clap::ValueEnum;
use clap::{Args, Subcommand};
use nara_project::workflow::asset::{SpriteOptions, TransactionOptions};
use std::path::{Path, PathBuf};

#[derive(Subcommand, Debug)]
pub(super) enum AssetCommand {
    Probe {
        path: PathBuf,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..=512))]
        max_ram_mb: Option<u64>,
    },
    Plan {
        path: PathBuf,
        #[arg(long,value_parser=positive)]
        target_height: Option<f32>,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..=512))]
        max_ram_mb: Option<u64>,
    },
    Apply(AssetApply),
    Mv(AssetMove),
    Cp(AssetMove),
    Recover {
        #[arg(long)]
        editor_ipc_dir: Option<PathBuf>,
    },
    SpriteSlice(SpriteSlice),
    SpriteAtlas(SpriteAtlas),
    ShaderScaffold {
        #[arg(value_parser=["2d","3d","post","ui"])]
        role: String,
    },
    #[cfg(feature = "delivery")]
    ShaderCheck {
        path: PathBuf,
    },
    #[cfg(feature = "delivery")]
    BakeLighting(BakeArgs),
    SchemaRefresh,
}

#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("proposal").required(true).multiple(true).args(["settings","target_height"])))]
pub(super) struct AssetApply {
    asset: PathBuf,
    #[arg(long)]
    settings: Option<String>,
    #[arg(long,value_parser=positive)]
    target_height: Option<f32>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    overwrite: bool,
    #[arg(long)]
    editor_ipc_dir: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub(super) struct AssetMove {
    source: PathBuf,
    destination: PathBuf,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    overwrite: bool,
    #[arg(long)]
    editor_ipc_dir: Option<PathBuf>,
}

#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("slice_mode").required(true).args(["cols","cell_width","alpha_islands"])))]
pub(super) struct SpriteSlice {
    source: PathBuf,
    #[arg(long,requires="rows",value_parser=clap::value_parser!(u32).range(1..))]
    cols: Option<u32>,
    #[arg(long,requires="cols",value_parser=clap::value_parser!(u32).range(1..))]
    rows: Option<u32>,
    #[arg(long,requires="cell_height",value_parser=clap::value_parser!(u32).range(1..))]
    cell_width: Option<u32>,
    #[arg(long,requires="cell_width",value_parser=clap::value_parser!(u32).range(1..))]
    cell_height: Option<u32>,
    #[arg(long)]
    alpha_islands: bool,
    #[arg(short = 'o', long)]
    out: Option<PathBuf>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    overwrite: bool,
}

#[derive(Args, Debug)]
pub(super) struct SpriteAtlas {
    source_dir: PathBuf,
    #[arg(long)]
    padding: Option<u32>,
    #[arg(long)]
    extrude: Option<u32>,
    #[arg(long)]
    max_size: Option<u32>,
    #[arg(long)]
    allow_rotation: bool,
    #[arg(short = 'o', long)]
    out: Option<PathBuf>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    overwrite: bool,
}

#[cfg(feature = "delivery")]
#[derive(Clone, Copy, Debug, ValueEnum)]
enum BakeMode {
    Indirect,
    Static,
    MixedShadowmask,
}

#[cfg(feature = "delivery")]
#[derive(Args, Debug)]
pub(super) struct BakeArgs {
    #[arg(long)]
    scene: Option<String>,
    #[arg(long, default_value_t = 32,value_parser=clap::value_parser!(u32).range(1..))]
    samples: u32,
    #[arg(long, default_value_t = 2)]
    bounces: u32,
    #[arg(long, default_value_t = 256)]
    atlas_size: u32,
    #[arg(short = 'o', long)]
    out: Option<PathBuf>,
    #[arg(long, value_enum)]
    mode: Option<BakeMode>,
    #[arg(long)]
    directional: bool,
    #[arg(long)]
    include_direct: bool,
    #[arg(long)]
    pin_baked: bool,
    #[arg(long)]
    dry_run: bool,
}

fn positive(s: &str) -> Result<f32, String> {
    s.parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.)
        .ok_or_else(|| "expected positive finite height".into())
}

fn tx(
    paths: Vec<PathBuf>,
    dry_run: bool,
    overwrite: bool,
    settings: Option<String>,
    height: Option<f32>,
    ipc: Option<PathBuf>,
) -> TransactionOptions {
    TransactionOptions {
        paths,
        dry_run,
        overwrite,
        settings,
        target_height: height,
        editor_ipc: ipc,
    }
}

pub(super) fn asset_command(a: AssetCommand, p: &Path) -> Result<Command, ParseError> {
    let project = p.to_path_buf();
    match a {
        AssetCommand::Probe { path, max_ram_mb } => Ok(Command::Probe {
            project,
            path: path.to_string_lossy().into_owned(),
            ram: max_ram_mb.map(|v| v * 1024 * 1024),
            plan: false,
            target_height: None,
        }),
        AssetCommand::Plan {
            path,
            target_height,
            max_ram_mb,
        } => Ok(Command::Probe {
            project,
            path: path.to_string_lossy().into_owned(),
            ram: max_ram_mb.map(|v| v * 1024 * 1024),
            plan: true,
            target_height,
        }),
        AssetCommand::Apply(x) => {
            if x.settings.is_none() && x.target_height.is_none() {
                return Err(ParseError::Usage(
                    "asset apply requires --settings or --target-height".into(),
                ));
            }
            Ok(Command::Transaction {
                project,
                action: "apply".into(),
                options: tx(
                    vec![x.asset],
                    x.dry_run,
                    x.overwrite,
                    x.settings,
                    x.target_height,
                    x.editor_ipc_dir,
                ),
            })
        }
        AssetCommand::Mv(x) => Ok(Command::Transaction {
            project,
            action: "mv".into(),
            options: tx(
                vec![x.source, x.destination],
                x.dry_run,
                x.overwrite,
                None,
                None,
                x.editor_ipc_dir,
            ),
        }),
        AssetCommand::Cp(x) => Ok(Command::Transaction {
            project,
            action: "cp".into(),
            options: tx(
                vec![x.source, x.destination],
                x.dry_run,
                x.overwrite,
                None,
                None,
                x.editor_ipc_dir,
            ),
        }),
        AssetCommand::Recover { editor_ipc_dir } => Ok(Command::Transaction {
            project,
            action: "recover".into(),
            options: tx(Vec::new(), false, false, None, None, editor_ipc_dir),
        }),
        AssetCommand::ShaderScaffold { role } => Ok(Command::Scaffold(role)),
        #[cfg(feature = "delivery")]
        AssetCommand::ShaderCheck { path } => Ok(Command::ShaderCheck(path)),
        AssetCommand::SchemaRefresh => Ok(Command::Schema {
            project,
            refresh: true,
        }),
        AssetCommand::SpriteSlice(x) => Ok(Command::Sprite {
            project,
            action: "sprite-slice".into(),
            options: SpriteOptions {
                paths: vec![x.source],
                output: x.out.map(absolute),
                dry_run: x.dry_run,
                overwrite: x.overwrite,
                cols: x.cols,
                rows: x.rows,
                cell_width: x.cell_width,
                cell_height: x.cell_height,
                alpha_islands: x.alpha_islands,
                ..Default::default()
            },
        }),
        AssetCommand::SpriteAtlas(x) => Ok(Command::Sprite {
            project,
            action: "sprite-atlas".into(),
            options: SpriteOptions {
                paths: vec![x.source_dir],
                output: x.out.map(absolute),
                dry_run: x.dry_run,
                overwrite: x.overwrite,
                padding: x.padding,
                extrude: x.extrude,
                max_size: x.max_size,
                allow_rotation: x.allow_rotation,
                ..Default::default()
            },
        }),
        #[cfg(feature = "delivery")]
        AssetCommand::BakeLighting(x) => {
            let explicit = x.mode.map(|mode| match mode {
                BakeMode::Indirect => nara_bake_lighting::BakeLightingMode::Indirect,
                BakeMode::Static => nara_bake_lighting::BakeLightingMode::Static,
                BakeMode::MixedShadowmask => nara_bake_lighting::BakeLightingMode::MixedShadowmask,
            });
            let mode =
                nara_bake_lighting::BakeLightingOptions::resolve_mode(explicit, x.include_direct)
                    .map_err(|e| ParseError::Usage(e.into()))?;
            Ok(Command::BakeLighting {
                project,
                options: nara_bake_lighting::BakeLightingOptions {
                    scene: x.scene,
                    samples: x.samples,
                    bounces: x.bounces,
                    atlas_size: x.atlas_size,
                    output_dir: x.out.map(absolute),
                    directional_lightmaps: x.directional,
                    pin_baked: x.pin_baked,
                    dry_run: x.dry_run,
                    mode,
                },
            })
        }
    }
}
