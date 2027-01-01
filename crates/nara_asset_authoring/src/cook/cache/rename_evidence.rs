use super::{ImportCacheKey, ImportCacheOptions, missing_as_none, read_cached};
use crate::{AssetSourcePath, ImportContext, ImporterRegistry, source::SourceDirectory};
use nara_core::ProjectWorkspaceLayout;
use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

/// Read-only NIC1 evidence. Companion observations carry explicit hashes. For a primary
/// source, rederive the key from the proposed bytes and the original sidecar and context.
#[derive(Default)]
pub struct RenameEvidence {
    keys: std::collections::HashSet<ImportCacheKey>,
    companions:
        std::collections::HashSet<(crate::AssetId, AssetSourcePath, blake3::Hash, blake3::Hash)>,
}
impl RenameEvidence {
    pub fn read(project: &Path, stop: &mut dyn FnMut() -> bool) -> io::Result<Self> {
        Self::read_with_deadline(project, stop, |start| {
            start.elapsed() >= Duration::from_secs(2)
        })
    }

    fn read_with_deadline(
        project: &Path,
        stop: &mut dyn FnMut() -> bool,
        mut expired: impl FnMut(Instant) -> bool,
    ) -> io::Result<Self> {
        let mut result = Self::default();
        let root = SourceDirectory::open_root(project)?;
        let Some(mut cache) =
            missing_as_none(root.open_nested_dir(ProjectWorkspaceLayout::IMPORT_CACHE_COMPONENTS))?
        else {
            return Ok(result);
        };
        for entry in cache.read_dir()? {
            if stop() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let Some(hex) = entry
                .name
                .to_str()
                .and_then(|n| n.strip_prefix("bundle-"))
                .and_then(|n| n.strip_suffix(".bin"))
            else {
                continue;
            };
            let Ok(hash) = blake3::Hash::from_hex(hex) else {
                continue;
            };
            let key = ImportCacheKey(hash);
            let start = Instant::now();
            let mut stopped = false;
            let mut cancel = || {
                if stop() {
                    stopped = true;
                    return true;
                }
                expired(start)
            };
            let mut options = ImportCacheOptions::unbounded(&mut cancel);
            // read_cached verifies the complete envelope before visiting the manifest.
            // Declining the bundle avoids product allocation, timestamp refresh and writes.
            let read = read_cached(&cache, key, Duration::MAX, None, &mut options, |manifest| {
                result.keys.insert(key);
                for (path, f) in manifest.files() {
                    if let Some(content) = f.content {
                        result
                            .companions
                            .insert((f.id, path.clone(), f.meta, content.hash));
                    }
                }
                Ok(false)
            });
            drop(options);
            if stopped || stop() {
                return Err(match read {
                    Err(e) if super::is_cancelled(&e) => e,
                    _ => io::ErrorKind::Interrupted.into(),
                });
            }
            let _ = read;
        }
        Ok(result)
    }
    pub fn matches(
        &self,
        path: &AssetSourcePath,
        bytes: &[u8],
        digest: blake3::Hash,
        context: &ImportContext<'_>,
        registry: &ImporterRegistry,
    ) -> bool {
        self.matches_prefix(path, &Self::source_prefix(bytes), digest, context, registry)
    }

    /// Reuse the length-delimited NIC1 source field across possible former owners.
    pub fn source_prefix(source: &[u8]) -> blake3::Hasher {
        ImportCacheKey::source_prefix(source)
    }

    pub fn matches_prefix(
        &self,
        path: &AssetSourcePath,
        prefix: &blake3::Hasher,
        digest: blake3::Hash,
        context: &ImportContext<'_>,
        registry: &ImporterRegistry,
    ) -> bool {
        let meta = context.meta().as_ron().as_bytes();
        if self.companions.contains(&(
            context.source_id(),
            path.clone(),
            blake3::hash(meta),
            digest,
        )) {
            return true;
        }
        if self.keys.is_empty() {
            return false;
        }
        let Ok(importer) = registry.resolve(context.meta()) else {
            return false;
        };
        let Ok(identity) = crate::importer::ImportIdentity::resolve(importer, context) else {
            return false;
        };
        let base =
            ImportCacheKey::from_prefix(prefix.clone(), meta, importer.version(), context.target());
        self.keys.contains(&base) || self.keys.contains(&base.contextual(&identity, context))
    }
}

#[cfg(test)]
mod tests {
    use super::super::ImportCache;
    use super::*;
    use crate::{ImportedBundle, NpakEntryKind};

    #[test]
    fn an_entry_deadline_skips_only_that_bundle_and_caller_cancellation_stops_the_scan() {
        let project = tempfile::tempdir().unwrap();
        let cache = ImportCache::new(project.path()).unwrap();
        for source in [b"first".as_slice(), b"second"] {
            let key = ImportCacheKey::new(source, b"meta", "v1", "host");
            cache
                .get_or_insert_bundle_with(key, || {
                    Ok::<_, io::Error>(ImportedBundle::primary_only(
                        "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
                        NpakEntryKind::Raw,
                        source.to_vec(),
                        vec![],
                    ))
                })
                .unwrap();
        }
        let read = || RenameEvidence::read(project.path(), &mut || false).unwrap();
        let all = read();
        assert_eq!(all.keys.len(), 2);
        let mut first = true;
        let partial = RenameEvidence::read_with_deadline(project.path(), &mut || false, |_| {
            std::mem::take(&mut first)
        })
        .unwrap();
        assert_eq!(partial.keys.len(), 1);
        assert!(partial.keys.is_subset(&all.keys));
        assert_eq!(read().keys, all.keys);
        // Cancel from within the bundle read, after the outer directory check.
        let inside = std::cell::Cell::new(false);
        let cancelled =
            RenameEvidence::read_with_deadline(project.path(), &mut || inside.get(), |_| {
                inside.set(true);
                false
            });
        assert!(matches!(cancelled, Err(error) if error.kind() == io::ErrorKind::Interrupted));
        assert!(
            matches!(RenameEvidence::read(project.path(), &mut || true), Err(error) if error.kind() == io::ErrorKind::Interrupted)
        );
    }
}
