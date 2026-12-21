pub use nara_asset_core::source::read_asset;
pub(crate) const ASSET_IGNORE_FILENAME: &str = ".naraignore";
mod project;
#[cfg(feature = "hot-reload")]
pub use project::update_known_sources;
pub use project::{ProjectAssetSource, open_indexed_source};
pub(crate) use project::{ReadMetaError, read_meta};
pub(crate) mod directory;
pub use directory::{
    LinkedSourceEntry, SourceDirectory, SourceDirectoryEntry, StagedSourceFile, same_file,
};
#[cfg(feature = "runtime")]
mod mount;
#[cfg(feature = "runtime")]
mod project_imports;
#[cfg(feature = "runtime")]
pub use mount::ProjectMount;
#[cfg(feature = "hot-reload")]
pub use mount::{ProjectCatalogueUpdate, ProjectInput};
#[cfg(feature = "runtime")]
pub use project_imports::{ProjectImport, ProjectImportError, ProjectImportInputs, ProjectImports};
