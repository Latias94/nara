//! Thin re-exports of [`nara_core::fs`] confined directory primitives for asset authoring.

#[cfg(feature = "cook")]
pub(crate) use nara_core::fs::{
    FileAccess as CacheFileAccess, FileEntry as CacheEntry, single_link,
};
pub use nara_core::fs::{
    LinkedEntry as LinkedSourceEntry, SafeDir as SourceDirectory,
    SafeDirEntry as SourceDirectoryEntry, StagedFile as StagedSourceFile, same_file,
};
