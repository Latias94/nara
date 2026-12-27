//! Pure-data, project-scoped graph compilation. No graph interpreter ships with the game.
use nara_asset::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
    SHADER_GRAPH_EXTENSIONS, SHADER_GRAPH_IMPORTER, VFX_GRAPH_EXTENSIONS, VFX_GRAPH_IMPORTER,
};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
mod shader;
pub(crate) use shader::interface as shader_interface;
mod vfx;
pub(crate) use vfx::validate_effect;
pub use vfx::{VfxEmitterNode, VfxGraphDocument};

pub const SOURCE_LIMIT: usize = 1024 * 1024;
const MAX_FILES: usize = 64;
const CLOSURE_LIMIT: usize = 16 * SOURCE_LIMIT;
#[derive(Debug, thiserror::Error, Serialize)]
#[error("{code} at {asset} ({node_id:?}, {port:?}): {message}")]
pub struct GraphDiagnostic {
    pub code: String,
    pub asset: String,
    pub node_id: Option<String>,
    pub port: Option<String>,
    pub stage: &'static str,
    pub message: String,
    pub suggestion: &'static str,
}
type Result<T> = std::result::Result<T, Box<GraphDiagnostic>>;
fn error(asset: &str, code: &str, message: impl ToString) -> Box<GraphDiagnostic> {
    Box::new(GraphDiagnostic {
        code: format!("nara.graph.{code}"),
        asset: asset.into(),
        node_id: None,
        port: None,
        stage: "graph",
        message: message.to_string(),
        suggestion: "Check the graph schema and typed connections with nara find shader-abi.",
    })
}
fn at(
    asset: &str,
    node: impl ToString,
    port: &str,
    code: &str,
    message: impl ToString,
) -> Box<GraphDiagnostic> {
    let mut e = error(asset, code, message);
    e.node_id = Some(node.to_string());
    e.port = Some(port.into());
    e
}

#[derive(Debug, Serialize)]
pub struct GraphProduct {
    #[serde(skip)]
    pub bytes: Vec<u8>,
    pub dependencies: Vec<nara_asset::AssetProductRef>,
    pub semantic_digest: [u8; 32],
    pub interface_digest: [u8; 32],
    pub payload_digest: [u8; 32],
    pub parameters: BTreeMap<String, String>,
}

trait Document: DeserializeOwned {
    fn children(&self) -> &BTreeSet<String>;
    fn schema(&self) -> u32;
}
fn parse<T: Document>(path: &str, bytes: &[u8]) -> Result<T> {
    if bytes.len() > SOURCE_LIMIT {
        return Err(error(path, "limit", "graph exceeds 1 MiB"));
    }
    let s = std::str::from_utf8(bytes).map_err(|e| error(path, "syntax", e))?;
    let doc: T = nara_asset::parse_authoring_ron(s).map_err(|e| error(path, "syntax", e))?;
    if doc.schema() != 1 {
        return Err(error(path, "schema", "expected schema 1"));
    }
    Ok(doc)
}

/// Resolve paths relative to each declaring file, inside the importer's original scope.
fn relative(parent: &str, child: &str) -> Option<String> {
    let mut parts: Vec<_> = parent.split('/').collect();
    parts.pop();
    for part in child.split('/') {
        match part {
            ".." => {
                parts.pop()?;
            }
            "." => {}
            "" => return None,
            _ => parts.push(part),
        }
    }
    Some(parts.join("/"))
}
fn documents<T: Document>(
    path: &str,
    bytes: &[u8],
    ctx: Option<&ImportContext<'_>>,
) -> Result<Vec<(String, T)>> {
    let mut docs = vec![(path.to_owned(), parse::<T>(path, bytes)?)];
    if docs[0].1.children().is_empty() {
        return Ok(docs);
    }
    let ctx =
        ctx.ok_or_else(|| error(path, "dependency", "subgraphs require project inspection"))?;
    let io = ctx
        .dependency_io()
        .ok_or_else(|| error(path, "dependency", "missing project reader"))?;
    let mut active = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut remaining = CLOSURE_LIMIT - bytes.len();
    let mut stack = vec![(ctx.source_id(), io.entry_path().to_owned(), 0usize, 0usize)];
    while let Some((id, entry, index, next)) = stack.pop() {
        active.insert(id);
        seen.insert(id);
        if docs[index].1.children().len() > MAX_FILES {
            return Err(error(&docs[index].0, "limit", "too many subgraphs"));
        }
        let Some(child) = docs[index].1.children().iter().nth(next) else {
            active.remove(&id);
            continue;
        };
        stack.push((id, entry.clone(), index, next + 1));
        let rel = relative(&entry, child)
            .ok_or_else(|| error(&docs[index].0, "dependency", "invalid subgraph path"))?;
        let file = if io.scope_prefix().is_empty() {
            rel.clone()
        } else {
            format!("{}/{rel}", io.scope_prefix())
        };
        let child_id = io
            .resolve_path(&rel)
            .map_err(|e| error(&file, "dependency", e))?;
        if active.contains(&child_id) {
            return Err(error(&file, "subgraph_cycle", format!("cycle via {entry}")));
        }
        if seen.contains(&child_id) {
            continue;
        }
        if docs.len() >= MAX_FILES {
            return Err(error(&file, "limit", "too many subgraphs"));
        }
        let (data, _meta) = ctx
            .read_dependency_source_with_meta(child_id, remaining.min(SOURCE_LIMIT))
            .map_err(|e| error(&file, "dependency", e))?;
        remaining -= data.len();
        let doc = parse(&file, &data)?;
        stack.push((child_id, rel, docs.len(), 0));
        docs.push((file, doc));
    }
    Ok(docs)
}

pub fn compile(
    importer: &str,
    path: &str,
    bytes: &[u8],
    ctx: Option<&ImportContext<'_>>,
) -> Result<GraphProduct> {
    match importer {
        SHADER_GRAPH_IMPORTER => shader::compile(path, bytes, ctx),
        VFX_GRAPH_IMPORTER => vfx::compile(path, bytes, ctx),
        _ => Err(error(path, "importer", "unknown graph importer")),
    }
}
struct GraphImporter {
    id: &'static str,
    version: String,
    extensions: &'static [&'static str],
    kind: NpakEntryKind,
}
impl AssetImporter for GraphImporter {
    fn id(&self) -> &str {
        self.id
    }
    fn version(&self) -> &str {
        &self.version
    }
    fn extensions(&self) -> &[&str] {
        self.extensions
    }
    fn product_dependency_edges(
        &self,
        product: &nara_asset::ImportedProduct,
    ) -> std::result::Result<Vec<nara_asset::AssetDependencyEdge>, ImportError> {
        if product.kind != self.kind {
            return Err(ImportError::adapter("unexpected graph product kind"));
        }
        if self.kind != NpakEntryKind::VfxEffect3d {
            return Ok(Vec::new());
        }
        let effect = nara_asset::VfxEffect3dAsset::from_cooked(&product.bytes)
            .map_err(ImportError::adapter)?;
        validate_effect(&effect).map_err(ImportError::adapter)?;
        Ok(effect
            .dependencies()
            .map(|(target, kind)| {
                nara_asset::AssetDependencyEdge::new(
                    target,
                    Some(kind),
                    nara_asset::AssetDependencyKind::Hard,
                )
            })
            .collect())
    }
    fn uses_source_path(&self) -> bool {
        true
    }
    fn source_limit(&self) -> usize {
        SOURCE_LIMIT
    }
    fn import(
        &self,
        bytes: &[u8],
        ctx: &ImportContext<'_>,
    ) -> std::result::Result<ImportedBundle, ImportError> {
        let path = ctx.source_path().map_or("graph", |p| p.as_str());
        let product =
            compile(self.id, path, bytes, Some(ctx)).map_err(|e| ImportError::adapter(*e))?;
        Ok(ImportedBundle::primary_only(
            ctx.source_id(),
            self.kind,
            product.bytes,
            product.dependencies,
        ))
    }
}
pub(crate) fn register(registry: &mut ImporterRegistry) -> std::result::Result<(), ImportError> {
    registry.register(GraphImporter {
        id: SHADER_GRAPH_IMPORTER,
        version: format!(
            "nara.shader-graph.nm3s.v1.{}",
            blake3::Hash::from(nara_pbr_shader::material_3d_bases_fingerprint())
        ),
        extensions: SHADER_GRAPH_EXTENSIONS,
        kind: NpakEntryKind::Shader3d,
    })?;
    registry.register(GraphImporter {
        id: VFX_GRAPH_IMPORTER,
        version: "nara.vfx-graph.nvfx.v1.2".into(),
        extensions: VFX_GRAPH_EXTENSIONS,
        kind: NpakEntryKind::VfxEffect3d,
    })
}
