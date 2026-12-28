//! Protocol validation and intra-bundle admission before NIC1 publication.
use super::companions::PreSpawnCompanionSnapshot;
use super::*;
use crate::diagnostics::DiagnosticSeverity;
use nara_asset::{ImportedProduct, ProductCompression};
use nara_core::fs::single_link;
use nara_dev_protocol::external_tool::{
    ExternalDiagnosticLevel, ExternalProductCompression, ExternalToolStatus,
};

impl ExternalImporterBridge {
    pub(super) fn collect(
        &self,
        ctx: &ImportContext<'_>,
        root: SafeDir,
        response: ExternalImporterResponse,
        exec_started: SystemTime,
        pre_snapshot: &BTreeMap<String, PreSpawnCompanionSnapshot>,
    ) -> Result<ImportedBundle, ExternalToolError> {
        let invalid = |message: &str| ExternalToolError::Invalid(message.into());
        if response.protocol_version != EXTERNAL_IMPORTER_PROTOCOL_VERSION {
            return Err(invalid("unsupported protocol_version"));
        }
        // The tool reports its own build identity. When `content_digest` is configured,
        // `VerifiedExecutableSnapshot` already proved it equals `actual_binary_blake3`.
        let expected_fingerprint = self
            .spec
            .content_digest
            .as_deref()
            .unwrap_or(&self.spec.version);
        if response.tool_fingerprint != expected_fingerprint {
            return Err(invalid("invalid or mismatched tool_fingerprint"));
        }
        response
            .validate()
            .map_err(|e| ExternalToolError::Invalid(format!("invalid response: {e}")))?;

        let mut messages = Vec::new();
        for message in response.diagnostics {
            let severity = match message.level {
                ExternalDiagnosticLevel::Info => DiagnosticSeverity::Info,
                ExternalDiagnosticLevel::Warning => DiagnosticSeverity::Warning,
                ExternalDiagnosticLevel::Error => DiagnosticSeverity::Error,
            };
            let mut diagnostic = Diagnostic::new(message.code, severity, "import", message.message);
            diagnostic.asset_id = Some(ctx.source_id());
            diagnostic.path = ctx.source_path().map(ToString::to_string);
            messages.push(diagnostic);
        }
        if response.status != ExternalToolStatus::Ok
            || !crate::diagnostics::diagnostics_ok(&messages)
        {
            return Err(ExternalToolError::Rejected(messages));
        }

        companions::record(
            &self.project_root,
            ctx,
            response.dependencies,
            pre_snapshot,
            exec_started,
        )?;
        let mut primary = None;
        let mut others = Vec::new();
        let mut embedded_deps_by_product: BTreeMap<AssetProductRef, BundleEvidence> =
            BTreeMap::new();
        let mut remaining = MAX_BUNDLE;
        for product in response.products {
            let path_str = product
                .path
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 product path"))?;
            if path_str.contains('\\') {
                return Err(invalid("product path must use '/' separators"));
            }
            let path = VfsPath::new(path_str)?;
            let mut parts = path.as_str().rsplitn(2, '/');
            let filename = parts.next().ok_or_else(|| invalid("missing filename"))?;
            let mut parent = None;
            if let Some(prefix) = parts.next() {
                for part in prefix.split('/') {
                    parent = Some(parent.as_ref().unwrap_or(&root).open_dir(part)?);
                }
            }
            let kind = resolve_product_kind(&product.kind)?;
            let mut file = parent.as_ref().unwrap_or(&root).open_file(filename)?;
            if !single_link(&file)? {
                return Err(invalid("hard-linked output"));
            }
            let bytes = read_product_file(&mut file, kind, remaining)?;
            remaining = remaining.saturating_sub(bytes.len());
            let reference = match product.name {
                Some(name) => AssetProductRef::named(ctx.source_id(), &name)
                    .ok_or_else(|| invalid("empty product name"))?,
                None => {
                    if primary.is_some() {
                        return Err(invalid("duplicate primary product"));
                    }
                    AssetProductRef::primary(ctx.source_id())
                }
            };

            // Validate built-in payloads BEFORE returning `ImportedBundle` so corrupt products
            // from external helpers can never poison NIC1 caches.
            let embedded_deps =
                admit_payload(reference, kind, &bytes, &product.product_dependencies)?;

            if product.product_dependencies.contains(&reference)
                || embedded_deps.refs.all().any(|r| r == reference)
            {
                return Err(ExternalToolError::Invalid(format!(
                    "product {reference} cannot depend on itself"
                )));
            }
            embedded_deps_by_product.insert(reference, embedded_deps);
            let imported =
                ImportedProduct::new(reference, kind, bytes, product.product_dependencies)
                    .with_compression(map_compression(product.compression));
            if reference.is_primary() {
                primary = Some(imported);
            } else {
                others.push(imported);
            }
        }

        let bundle =
            ImportedBundle::new(primary.ok_or_else(|| invalid("missing primary"))?, others)?;
        validate_bundle_internal_graph(&bundle, &embedded_deps_by_product)?;

        let mut diagnostics = self
            .run
            .diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if diagnostics.len() + messages.len() > 4096 {
            return Err(invalid("too many tool diagnostics in one session"));
        }
        diagnostics.extend(messages);
        Ok(bundle)
    }
}

fn map_compression(compression: ExternalProductCompression) -> ProductCompression {
    match compression {
        ExternalProductCompression::Auto => ProductCompression::Auto,
        ExternalProductCompression::None => ProductCompression::None,
        ExternalProductCompression::Lz4 => ProductCompression::Lz4,
        ExternalProductCompression::Zstd => ProductCompression::Zstd,
    }
}

pub(super) fn read_product_file(
    file: &mut fs::File,
    kind: NpakEntryKind,
    remaining: usize,
) -> io::Result<Vec<u8>> {
    let limit =
        crate::delivery::product_byte_limit(kind).map_or(remaining, |limit| remaining.min(limit));
    read_bounded(file, limit)
}

pub(super) fn resolve_product_kind(raw: &str) -> Result<NpakEntryKind, ExternalToolError> {
    if let Some(kind) = NpakEntryKind::from_builtin_name(raw) {
        ensure_builtin_kind_supported(kind)?;
        return Ok(kind);
    }
    if !raw.contains('.') {
        return Err(ExternalToolError::InvalidProductKind {
            kind: raw.to_owned(),
            reason: "unknown built-in kind; custom kinds must be namespaced with '.' (for example 'vendor.asset.v1')",
        });
    }
    NpakEntryKind::custom(raw).map_err(|_| ExternalToolError::InvalidProductKind {
        kind: raw.to_owned(),
        reason: "custom kind must have nonempty dot-separated ASCII alphanumeric, hyphen, or underscore segments",
    })
}

fn ensure_builtin_kind_supported(kind: NpakEntryKind) -> Result<(), ExternalToolError> {
    #[cfg(not(feature = "gameplay"))]
    if kind == NpakEntryKind::Gameplay {
        return Err(ExternalToolError::InvalidProductKind {
            kind: kind.to_string(),
            reason: "Gameplay catalogs require the gameplay Cook feature",
        });
    }
    #[cfg(not(feature = "ai"))]
    if kind == NpakEntryKind::AiBundle {
        return Err(ExternalToolError::InvalidProductKind {
            kind: kind.to_string(),
            reason: "built-in AI product kind requires the `ai` Cook feature",
        });
    }
    #[cfg(not(feature = "2d"))]
    if matches!(kind, NpakEntryKind::Shader2d | NpakEntryKind::NavMesh2d) {
        return Err(ExternalToolError::InvalidProductKind {
            kind: kind.to_string(),
            reason: "built-in 2D product kind requires the `2d` Cook feature",
        });
    }
    #[cfg(not(feature = "3d"))]
    if matches!(
        kind,
        NpakEntryKind::Shader3d
            | NpakEntryKind::VfxEffect3d
            | NpakEntryKind::NavMesh3d
            | NpakEntryKind::SkeletalClip
            | NpakEntryKind::PoseDatabase
    ) {
        return Err(ExternalToolError::InvalidProductKind {
            kind: kind.to_string(),
            reason: "built-in 3D product kind requires the `3d` Cook feature",
        });
    }
    let _ = kind;
    Ok(())
}

#[derive(Debug)]
pub(crate) struct BundleEvidence {
    pub(crate) refs: crate::delivery::product_validation::References,
    #[cfg(feature = "3d")]
    material: Option<Box<nara_asset::model::Material3dAsset>>,
}

pub(crate) fn admit_payload(
    product: AssetProductRef,
    kind: NpakEntryKind,
    bytes: &[u8],
    dependencies: &[AssetProductRef],
) -> Result<BundleEvidence, ExternalToolError> {
    use crate::delivery::product_validation;
    // Early feature gate for direct admission, including calls without wire resolution.
    ensure_builtin_kind_supported(kind)?;
    let (decoded, refs) =
        product_validation::decode(product, kind, bytes, dependencies).map_err(|reason| {
            ExternalToolError::InvalidProductPayload {
                kind,
                product,
                reason,
            }
        })?;
    #[cfg(not(feature = "3d"))]
    drop(decoded);
    Ok(BundleEvidence {
        refs,
        #[cfg(feature = "3d")]
        material: match decoded {
            product_validation::Decoded::Material3d(material) => Some(material),
            _ => None,
        },
    })
}

/// Rejects same-bundle product dependency cycles (including embedded payload links) before the
/// bundle can enter NIC1.
pub(super) fn validate_bundle_internal_graph(
    bundle: &ImportedBundle,
    embedded_deps: &BTreeMap<AssetProductRef, BundleEvidence>,
) -> Result<(), ExternalToolError> {
    #[cfg(feature = "3d")]
    for product in bundle.products() {
        let invalid = |reason: String| ExternalToolError::InvalidProductPayload {
            kind: product.kind,
            product: product.reference,
            reason,
        };
        let check = |target, expected| {
            if let Some(dep) = bundle.get(target)
                && dep.kind != expected
            {
                return Err(invalid(format!(
                    "{target} requires {expected:?}, got {:?}",
                    dep.kind
                )));
            }
            Ok(())
        };
        if let Some(evidence) = embedded_deps.get(&product.reference)
            && matches!(
                product.kind,
                NpakEntryKind::Material3d | NpakEntryKind::VfxEffect3d
            )
        {
            for &(target, kind) in &evidence.refs.required_typed {
                check(target, kind)?;
            }
            if let Some(mat) = &evidence.material
                && let Some(shader) = mat.custom_shader().and_then(|r| bundle.get(r))
            {
                crate::delivery::prove_material_3d(mat, &shader.bytes).map_err(invalid)?;
            }
        }
    }
    let graph: BTreeMap<AssetProductRef, Vec<AssetProductRef>> = bundle
        .products()
        .map(|product| {
            let mut edges = product.dependencies.clone();
            if let Some(embedded) = embedded_deps.get(&product.reference) {
                edges.extend(embedded.refs.all());
            }
            (product.reference, edges)
        })
        .collect();
    if let Some(cycle) = crate::delivery::product_graph::find_product_cycle(&graph, || {
        Ok::<_, ExternalToolError>(())
    })? {
        return Err(ExternalToolError::Invalid(format!(
            "product dependency cycle: {}",
            crate::delivery::dependency_chain(&cycle)
        )));
    }
    Ok(())
}
