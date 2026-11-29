use std::{error::Error, fmt, io::Cursor, num::NonZeroU64, sync::Arc};

use baozi::{
    AssetIo, AssetLength, AssetOpenError, AssetOpenErrorKind, AssetOpenStage, AssetOpenWorkError,
    AssetPath, AuthorityDomain, FormatFailureDetailValue, ImportCause, ImportConfigOverlay,
    ImportLossKind, ImportReport, ImportRequest, ImportRequestLayer, ImportRunError, LossPolicy,
    OpenedAsset,
};
use nara_asset::{AssetSourcePath, ImportContext, ImportDependencyIo, ImportError};

pub(super) fn read(bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportReport, ImportError> {
    let importer = baozi::Importer::new().map_err(ImportError::adapter)?;
    let Some(dependencies) = ctx.dependency_io() else {
        let path = ctx.source_path().map_or("model", AssetSourcePath::as_str);
        let path = AssetPath::new(path).map_err(ImportError::adapter)?;
        let plan = importer.default_plan().map_err(ImportError::adapter)?;
        return plan
            .read_bytes(path, bytes, Default::default())
            .map_err(read_error);
    };

    let request = ImportRequest::new().with_caller_layer(ImportRequestLayer::new(
        ImportConfigOverlay::default().with_loss_policy(
            LossPolicy::preserve_or_fail().allow(ImportLossKind::OptionalDependencyUnavailable),
        ),
    ));
    let plan = importer
        .plan(&request, Default::default())
        .map_err(ImportError::adapter)?;
    let entry = AssetPath::new(dependencies.entry_path()).map_err(ImportError::adapter)?;
    let dependencies = dependencies
        .prepare_streaming()
        .map_err(ImportError::adapter)?;
    let authority = ProjectIo {
        domain: AuthorityDomain::new(),
        entry: entry.clone(),
        primary: Arc::from(bytes),
        dependencies,
    };
    // The default same-authority resolver bases each relative lookup on its declaring file.
    let report = plan
        .read_asset(&authority, entry, Default::default())
        .map_err(read_error)?;
    if report
        .successful_input_manifest()
        .counts()
        .unavailable_relation_record_count()
        > 0
    {
        authority.dependencies.invalidate_observations();
    }
    Ok(report)
}

fn read_error(error: ImportRunError) -> ImportError {
    ImportError::adapter(BaoziReadError(error))
}

#[derive(Debug)]
struct BaoziReadError(ImportRunError);

impl fmt::Display for BaoziReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(failure) = self.0.operation_failure() else {
            return fmt::Display::fmt(&self.0, formatter);
        };
        write!(formatter, "{failure} in '{}'", failure.source_identity())?;
        if let ImportCause::Format(envelope) = failure.cause() {
            let details = envelope.details();
            if !details.is_empty() {
                for (index, detail) in details.iter().enumerate() {
                    formatter.write_str(if index == 0 { " (" } else { ", " })?;
                    write!(formatter, "{}=", detail.key())?;
                    match detail.value() {
                        FormatFailureDetailValue::String(value) => write!(formatter, "{value:?}"),
                        FormatFailureDetailValue::Unsigned(value) => write!(formatter, "{value}"),
                        FormatFailureDetailValue::Signed(value) => write!(formatter, "{value}"),
                    }?;
                }
                formatter.write_str(")")?;
            }
        }
        Ok(())
    }
}

impl Error for BaoziReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

struct ProjectIo {
    domain: AuthorityDomain,
    entry: AssetPath,
    primary: Arc<[u8]>,
    dependencies: ImportDependencyIo,
}

impl AssetIo for ProjectIo {
    fn authority_domain(&self) -> AuthorityDomain {
        self.domain.clone()
    }

    fn open_work_bound(&self, path: &AssetPath) -> Result<NonZeroU64, AssetOpenWorkError> {
        // Bill for the entry comparison and owned path copy in either branch.
        let adapter_work = 2 * path.as_str().len() as u64 + 16;
        let project_work = if path == &self.entry {
            0
        } else {
            self.dependencies.open_path_work_bound(path.as_str()).get()
        };
        adapter_work
            .checked_add(project_work)
            .and_then(NonZeroU64::new)
            .ok_or(AssetOpenWorkError::Overflow)
    }

    fn open(&self, path: &AssetPath) -> Result<OpenedAsset, AssetOpenError> {
        let retained = path.try_clone().map_err(|_| {
            AssetOpenError::new(AssetOpenStage::Open, AssetOpenErrorKind::CapacityExceeded)
        })?;
        if path == &self.entry {
            return Ok(OpenedAsset::new(
                self.domain.clone(),
                retained,
                Cursor::new(Arc::clone(&self.primary)),
                Some(AssetLength::Exact(self.primary.len() as u64)),
            ));
        }

        let (reader, len) = self
            .dependencies
            .open_path(path.as_str())
            .map_err(|error| AssetOpenError::from_io(AssetOpenStage::Open, error))?;
        Ok(OpenedAsset::new(
            self.domain.clone(),
            retained,
            reader,
            Some(AssetLength::Hint(len)),
        )
        .with_backend_hard_limit(ImportDependencyIo::STREAM_BYTE_LIMIT))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::AssetMeta;

    fn model_meta() -> AssetMeta {
        AssetMeta::from_ron(concat!(
            "AssetMeta(id: \"0193a100-1111-7000-8000-000000000001\", ",
            "importer: \"nara.baozi\", settings: ())",
        ))
        .unwrap()
    }

    #[test]
    fn byte_only_import_keeps_the_logical_source_path() {
        let meta = model_meta();
        let path = AssetSourcePath::new("models/triangle.obj").unwrap();
        let context = ImportContext::new(&meta, "test").with_source_path(&path);
        let report = read(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n", &context).unwrap();
        assert_eq!(report.source().as_str(), path.as_str());
        assert_eq!(
            report
                .successful_input_manifest()
                .counts()
                .node_class_count(),
            1
        );
    }

    #[test]
    fn invalid_gltf_reports_accessor_evidence_and_preserves_the_typed_failure() {
        let meta = model_meta();
        let path = AssetSourcePath::new("models/invalid.gltf").unwrap();
        let context = ImportContext::new(&meta, "test").with_source_path(&path);
        let bytes = br#"{
            "asset": {"version": "2.0"},
            "accessors": [{"componentType": 5126, "count": 0, "type": "SCALAR"}]
        }"#;
        let error = read(bytes, &context).unwrap_err();
        let message = error.to_string();
        for text in [
            "gltf.invalid_accessor",
            "models/invalid.gltf",
            "subject=\"accessor\"",
            "index=0",
            "accessor count must be positive",
        ] {
            assert!(message.contains(text), "{message}");
        }
        let run_error = error
            .source()
            .and_then(Error::source)
            .and_then(|source| source.downcast_ref::<ImportRunError>())
            .unwrap();
        assert!(matches!(
            run_error.operation_failure().unwrap().cause(),
            ImportCause::Format(_)
        ));
    }
}
