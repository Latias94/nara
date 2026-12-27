use super::*;
use nara_pbr_shader::{
    Material3dBindingKind as Kind, Shader3dAsset, compile_material_3d_wesl, shader_graph::*,
};
use nara_render_frame::shader::WeslSource;
impl Document for ShaderGraphDocument {
    fn children(&self) -> &BTreeSet<String> {
        &self.subgraphs
    }
    fn schema(&self) -> u32 {
        self.schema
    }
}

fn diagnostic(
    path: &str,
    origins: &BTreeMap<ShaderNodeId, String>,
    e: ShaderGraphError,
) -> Box<GraphDiagnostic> {
    use ShaderGraphError::*;
    let (node, port, code) = match &e {
        DisplacementHistoryUnsupported(id) => {
            (*id, "world_offset", "displacement_history_unsupported")
        }
        VertexViewDirection(id) => (*id, "world_offset", "vertex_view_direction"),
        InvalidPort(p) => (p.node, "output", "invalid_port"),
        Cycle(id) => (*id, "input", "cycle"),
        InvalidSlot(id) => (*id, "slot", "invalid_slot"),
        InvalidSwizzle(id) => (*id, "mask", "invalid_swizzle"),
        TypeMismatch(id) => (*id, "input", "type_mismatch"),
        NonFinite(id) => (*id, "value", "non_finite"),
        InvalidDomain(id) => (*id, "value", "invalid_domain"),
        _ => return error(path, "invalid_graph", e),
    };
    let mut diag = at(
        origins.get(&node).map_or(path, String::as_str),
        node.0,
        port,
        code,
        e,
    );
    if code == "displacement_history_unsupported" {
        diag.suggestion =
            "Use Time, WindPhase, geometry, instance data or constants for vertex displacement."
    }
    diag
}

/// NM3S v1 stores the validated interface hash immediately before the shader digest,
/// WGSL suffix and trailing checksum. Only call after decoding or encoding the asset.
pub(crate) fn interface(bytes: &[u8]) -> [u8; 32] {
    let suffix = u32::from_le_bytes(bytes[18..22].try_into().unwrap()) as usize;
    let start = bytes.len() - suffix - 3 * 32;
    bytes[start..start + 32].try_into().unwrap()
}

pub(super) fn compile(
    path: &str,
    bytes: &[u8],
    ctx: Option<&ImportContext<'_>>,
) -> Result<GraphProduct> {
    let mut docs = documents::<ShaderGraphDocument>(path, bytes, ctx)?.into_iter();
    let (_, mut graph) = docs.next().unwrap();
    // Check before merging. f32::max can hide NaN or a negative root value.
    if !graph.vertex_bounds_padding.is_finite() || graph.vertex_bounds_padding < 0.0 {
        return Err(error(path, "declaration", "invalid vertex bounds padding"));
    }
    let mut origins: BTreeMap<_, _> = graph
        .nodes
        .keys()
        .map(|&id| (id, path.to_owned()))
        .collect();
    // Diagnose declarations in include order, independent of lexicographic map order.
    let mut names = BTreeMap::new();
    let mut parameter_slots = BTreeMap::new();
    let mut texture_slots = BTreeMap::new();
    let mut register = |file: &str, doc: &ShaderGraphDocument| -> Result<()> {
        doc.validate_declarations()
            .map_err(|e| error(file, "declaration", e))?;
        for (name, slot, is_texture) in doc
            .parameters
            .iter()
            .map(|(n, p)| (n, p.slot, false))
            .chain(
                doc.textures
                    .iter()
                    .map(|(n, t)| (n, u32::from(t.slot), true)),
            )
        {
            let used = if is_texture {
                &mut texture_slots
            } else {
                &mut parameter_slots
            };
            if let Some(first) = names.insert(name.clone(), file.to_owned()) {
                return Err(at(
                    file,
                    name,
                    "name",
                    "declaration",
                    format!("name already declared in {first}"),
                ));
            }
            if let Some(first) = used.insert(slot, file.to_owned()) {
                return Err(at(
                    file,
                    name,
                    "slot",
                    "declaration",
                    format!("slot {slot} already declared in {first}"),
                ));
            }
        }
        Ok(())
    };
    register(path, &graph)?;
    for (file, child) in docs {
        register(&file, &child)?;
        if graph.nodes.len() + child.nodes.len() > MAX_SHADER_NODES {
            return Err(error(&file, "limit", ShaderGraphError::TooManyNodes));
        }
        if child.tier != graph.tier
            || !child.vertex_bounds_padding.is_finite()
            || child.vertex_bounds_padding < 0.0
        {
            return Err(error(
                &file,
                "declaration",
                "invalid subgraph tier or bounds",
            ));
        }
        graph.vertex_bounds_padding = graph.vertex_bounds_padding.max(child.vertex_bounds_padding);
        for (id, node) in child.nodes {
            if graph.nodes.insert(id, node).is_some() {
                return Err(at(&file, id.0, "id", "duplicate_node", "duplicate node ID"));
            }
            origins.insert(id, file.clone());
        }
        graph.parameters.extend(child.parameters);
        graph.textures.extend(child.textures);
    }
    graph.subgraphs.clear();
    graph.normalize();
    for (&id, op) in &graph.nodes {
        for (index, input) in op.inputs().iter().enumerate() {
            if !graph
                .nodes
                .get(&input.node)
                .is_some_and(|source| source.provides_output(input.output))
            {
                return Err(at(
                    &origins[&id],
                    id.0,
                    &format!("input[{index}]"),
                    "invalid_port",
                    format!("missing node or output {input:?}"),
                ));
            }
        }
    }
    let lowered = graph
        .emit_wesl()
        .map_err(|e| diagnostic(path, &origins, e))?;
    let semantic_digest =
        blake3::hash(&serde_json::to_vec(&graph).map_err(|e| error(path, "digest", e))?).into();
    let io = ctx.and_then(ImportContext::dependency_io);
    let entry = io.as_ref().map_or("graph.3d.wesl", |p| p.entry_path());
    let directory = entry
        .rsplit_once('/')
        .map_or(String::new(), |(dir, _)| format!("{dir}/"));
    let virtual_path = format!("{directory}graph.3d.wesl");
    let shader = compile_material_3d_wesl(
        WeslSource::new(&virtual_path, &lowered.source),
        lowered.layout.as_ref(),
        lowered.options,
        |module, limit| {
            let reader = io.as_ref().ok_or("no project reader")?;
            String::from_utf8(reader.read_path(module, limit).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())
        },
    )
    .map_err(|e| {
        let message = e.to_string();
        let line = message.split_once(&virtual_path).and_then(|(_, tail)| {
            tail.strip_prefix(':')?
                .split(':')
                .next()?
                .parse::<usize>()
                .ok()
        });
        let node = line.and_then(|n| lowered.source_lines.get(&n).copied());
        let mut diag = if let Some(id) = node
            && let Some(file) = origins.get(&id)
        {
            let port = match graph.nodes[&id] {
                ShaderNodeOp::VertexDisplaceOutput { .. } => "world_offset",
                ShaderNodeOp::SurfaceOutput { .. } => "surface",
                _ => "output",
            };
            at(file, id.0, port, "lowering", &message)
        } else {
            error(path, "lowering", &message)
        };
        diag.stage = "wesl";
        diag
    })?;
    let bindings = shader.resource_layout().bindings();
    let has = |slot, kind| bindings.iter().any(|b| b.binding == slot && b.kind == kind);
    for (name, texture) in &graph.textures {
        if !has(4 + u32::from(texture.slot), Kind::Texture2d) || !has(6, Kind::Sampler) {
            return Err(at(
                &names[name],
                name,
                "slot",
                "interface",
                "declared texture or shared G3:6 sampler is missing from the lowered graph",
            ));
        }
    }
    if shader.parameter_layout() != lowered.layout.as_ref()
        || shader.previous_parameters_binding().is_some()
    {
        return Err(error(
            path,
            "interface",
            "graph parameters disagree with reflection",
        ));
    }
    let parameters = shader
        .parameter_layout()
        .into_iter()
        .flat_map(|layout| layout.fields())
        .map(|field| (field.id().to_owned(), field.name().to_owned()))
        .collect();
    let bytes = Shader3dAsset::from_compiled(shader)
        .encode_cooked()
        .map_err(|e| error(path, "encode", e))?;
    Ok(GraphProduct {
        semantic_digest,
        interface_digest: interface(&bytes),
        payload_digest: blake3::hash(&bytes).into(),
        bytes,
        parameters,
        dependencies: vec![],
    })
}
