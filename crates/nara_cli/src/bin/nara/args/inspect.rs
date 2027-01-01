#[cfg(feature = "delivery")]
use super::Target;
use super::{InspectTarget, ParseError};
use clap::{Args, Subcommand};

#[derive(Subcommand, Debug)]
pub(super) enum InspectArgs {
    Project,
    Scene {
        scene: String,
    },
    Asset {
        asset: String,
    },
    Space(SpaceArgs),
    Schema {
        #[arg(long)]
        example: Option<String>,
    },
    #[cfg(feature = "delivery")]
    ExportProfile {
        #[arg(long)]
        preset: Option<String>,
        #[arg(long, value_enum)]
        target: Option<Target>,
    },
    PrefabProvenance {
        #[arg(long)]
        scene: Option<String>,
        #[arg(long)]
        entity: Option<nara_core::EntityUuid>,
    },
}

#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("selection").required(true).args(["digest","query"])))]
pub(super) struct SpaceArgs {
    #[arg(long, conflicts_with = "query")]
    digest: bool,
    #[arg(long, conflicts_with = "digest")]
    query: Option<String>,
    #[arg(long)]
    scene: Option<String>,
}

pub(super) fn inspect_target(a: InspectArgs) -> Result<InspectTarget, ParseError> {
    match a {
        InspectArgs::Project => Ok(InspectTarget::Project),
        InspectArgs::Scene { scene } => Ok(InspectTarget::Scene(scene)),
        InspectArgs::Asset { asset } => Ok(InspectTarget::Asset(asset)),
        InspectArgs::Schema { example } => Ok(example
            .map(InspectTarget::SchemaExample)
            .unwrap_or(InspectTarget::Project)),
        InspectArgs::Space(s) => {
            if s.digest {
                Ok(InspectTarget::SpatialDigest(s.scene))
            } else {
                Ok(InspectTarget::SpatialQuery {
                    scene: s.scene,
                    spec: s.query.ok_or_else(|| {
                        ParseError::Usage("inspect space requires --digest or --query".into())
                    })?,
                })
            }
        }
        #[cfg(feature = "delivery")]
        InspectArgs::ExportProfile { preset, target } => Ok(InspectTarget::ExportProfile(
            nara_project::workflow::ExportOptions {
                target: target.map(|t| match t {
                    Target::Host => nara_project::workflow::ExportTarget::Host,
                    Target::Web => nara_project::workflow::ExportTarget::Web,
                }),
                preset,
                ..Default::default()
            },
        )),
        InspectArgs::PrefabProvenance { scene, entity } => Ok(InspectTarget::Prefab(scene, entity)),
    }
}
