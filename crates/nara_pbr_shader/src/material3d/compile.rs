//! Compilation and validation of authored material hooks.
use super::*;

impl Material3dHooks {
    pub(super) fn record(&mut self, name: &str) {
        match name {
            "vertex_displace" => self.vertex_displace = true,
            "surface_override" => self.surface_override = true,
            "shadow_receiver_offset" => self.shadow_receiver_offset = true,
            "shadow_coverage" => self.shadow_coverage = true,
            "direct_light_custom" => self.direct_light_custom = true,
            "indirect_light_custom" => self.indirect_light_custom = true,
            "lighting_custom" => self.lighting_custom = true,
            _ => {}
        }
    }

    fn contains(self, hook: Hook) -> bool {
        match hook {
            Hook::Vertex => self.vertex_displace,
            Hook::Surface => self.surface_override,
            Hook::ShadowReceiver => self.shadow_receiver_offset,
            Hook::ShadowCoverage => self.shadow_coverage,
            Hook::DirectLight => self.direct_light_custom,
            Hook::IndirectLight => self.indirect_light_custom,
            Hook::Lighting => self.lighting_custom,
        }
    }
}

/// Compiles an authored WGSL material against hook ABI v2 and the stock mesh and coverage passes.
///
/// `vertex_displace` runs on morphed, skinned, world-transformed vertices in the camera and
/// shadow passes. All hooks receive the unmodified per-instance tint and custom values
/// as instance_color and instance_custom. Its `instance_index` identifies the same draw across those passes.
/// It returns `VertexDisplacement(world_offset, world_normal, world_tangent)`. The offset uses
/// world axes in meters and is applied before the camera-relative projection. It can read shared
/// vertex geometry, `world_wind_noise` with `world_wind_sampler` at `input.wind_uv`, and custom
/// group 3 bindings with vertex visibility. The periodic wind UV includes advection and preserves
/// local vertex detail at large world coordinates.
/// `surface_override` shares its inputs and alpha threshold across color and coverage passes
/// and can read shared draw and surface buffers, stock material maps, and custom bindings.
/// Finite alpha and cutoff values are clamped to `[0, 1]`. Non-finite values use alpha `0`
/// and cutoff `1` in every pass.
/// Optional `fn shadow_coverage(input: ShadowCoverageInput) -> f32` returns the final alpha
/// against the stock cutoff for masked depth and shadow passes. It must reproduce the color
/// pass cutout. Transmission-capable Full PBR shadows still evaluate the surface for metallic.
/// UVs are raw mesh coordinates. `base_color_alpha` includes stock mapping, material and
/// instance tint and enabled vertex colors. Resource access matches `surface_override`.
/// Optional shadow_receiver_offset returns a world-axis offset in metres for CSM and local
/// shadow lookups. It executes inside the light loop, so use the supplied UV gradients.
/// A nonzero offset replaces the triangle's normal bias and receiver-plane slope.
/// Include any required outward bias in the returned offset.
/// `direct_light_custom` evaluates each contributing light in the lit tiers. Light kinds 0–3
/// denote directional, point, spot, and area lights. Radiance includes attenuation and cookies.
/// Shadow visibility is separate and stock contributions already include it. For an area light,
/// the direction points to the emitter center and radiance integrates the diffuse sample weights.
/// The stock specular term includes the separate area specular sample.
/// `indirect_light_custom` evaluates once per lit fragment. Its incoming irradiance combines
/// ambient, environment, baked, and screen lighting. The stock terms include BRDF and occlusion.
/// Both hooks return outgoing linear diffuse and specular radiance. The renderer still applies
/// its clearcoat and sheen composition, emissive, final color hook, and fog.
/// Sampling in these hooks requires explicit gradients, LOD, or loads. The clustered loop and
/// the branch that selects lit shading can vary across a fragment quad.
/// `lighting_custom` can also access the main pass's view and lighting resources, including
/// `scene_color_image` and `scene_color_sampler` when enabled. Its `screen_uv` is normalized
/// to the bound scene-color texture. `clamp_scene_color_uv` insets to the active viewport's
/// texel centers for both the full attachment and the viewport-local transmission mip chain.
/// `nara_screen_indirect(input)` returns diffuse irradiance and `nara_ambient_occlusion(input)`
/// returns screen-space visibility. Binding 14 is `screen_indirect_ao` (RGB irradiance, A
/// visibility). The helpers read the opaque surface's lighting at the fragment's pixel, including
/// from scene-color hooks. Layouts without the binding return zero irradiance and full visibility.
/// `surface_override` can also read the shared view uniform, including the climate weights in
/// `view.globals`. The camera, depth and shadow passes bind the same environment snapshot.
/// Hook shaders require error-level `derivative_uniformity` diagnostics.
pub fn compile_material_3d(
    source: &str,
    layout: Option<&MaterialParameterLayout>,
    options: Material3dOptions,
) -> Result<CompiledMaterial3d, ShaderCompileError> {
    compile(source, layout, options, |_| None)
}

/// Lowers WESL, resolves imports, and compiles the material with authored locations in diagnostics.
#[cfg(feature = "shader-wesl")]
pub fn compile_material_3d_wesl(
    source: WeslSource<'_>,
    layout: Option<&MaterialParameterLayout>,
    options: Material3dOptions,
    read_import: impl FnMut(&str, usize) -> Result<String, String>,
) -> Result<CompiledMaterial3d, ShaderCompileError> {
    let lowered =
        lower_wesl(source.with_modules(crate::NARA_MODULES), read_import).map_err(|error| {
            match error {
                WeslError::SourceLimit => ShaderCompileError::TooLarge,
                error => ShaderCompileError::Invalid(error.to_string()),
            }
        })?;
    compile_material_3d_lowered(&lowered, layout, options)
}

/// Compiles a material after project-specific WESL resolution has identified its source files.
#[cfg(feature = "shader-wesl")]
pub fn compile_material_3d_lowered(
    lowered: &LoweredWesl,
    layout: Option<&MaterialParameterLayout>,
    options: Material3dOptions,
) -> Result<CompiledMaterial3d, ShaderCompileError> {
    if lowered.has_module_directives() {
        return Err(ShaderCompileError::Invalid(
            "material hooks cannot add module-wide shader directives".to_owned(),
        ));
    }
    compile(lowered.wgsl(), layout, options, |offset| {
        lowered.location(offset, 0)
    })
}

fn compile(
    authored: &str,
    layout: Option<&MaterialParameterLayout>,
    options: Material3dOptions,
    origin: impl Fn(usize) -> Option<String>,
) -> Result<CompiledMaterial3d, ShaderCompileError> {
    let options = options.canonical();
    if !options.vertex_bounds_padding.is_finite() || options.vertex_bounds_padding < 0.0 {
        return Err(ShaderCompileError::InvalidVertexBoundsPadding);
    }
    if options.tier == MaterialLayoutTier::MToon {
        return Err(ShaderCompileError::Invalid(
            "MaterialLayoutTier::MToon uses dedicated stock MToon shaders and does not support custom .3d.wesl hooks".to_owned(),
        ));
    }
    if authored.len() > MAX_MATERIAL_3D_SOURCE_BYTES {
        return Err(ShaderCompileError::TooLarge);
    }
    let authored_location = |offset: usize| {
        origin(offset).unwrap_or_else(|| {
            let offset = offset as u32;
            wgsl_location(authored, Span::new(offset, offset))
        })
    };
    let mut hooks = Material3dHooks::default();
    for (declaration, name, _) in tokens::declarations(authored) {
        if declaration == "fn" {
            hooks.record(name);
        }
    }
    let reserved = if hooks.shadow_coverage {
        use crate::builtin::*;
        match options.tier {
            MaterialLayoutTier::FullPbr if options.uses_scene_color => {
                PBR_MATERIAL_FULL_SCENE_COVERAGE_RESERVED_NAMES
            }
            MaterialLayoutTier::FullPbr => PBR_MATERIAL_FULL_COVERAGE_RESERVED_NAMES,
            MaterialLayoutTier::LeanPbr => PBR_MATERIAL_LEAN_COVERAGE_RESERVED_NAMES,
            MaterialLayoutTier::UnlitCustom => PBR_MATERIAL_UNLIT_COVERAGE_RESERVED_NAMES,
            MaterialLayoutTier::MToon => &[],
        }
    } else if options.supports_transmission() {
        PBR_MATERIAL_FULL_SCENE_RESERVED_NAMES
    } else {
        options.tier.reserved_names()
    };
    for (declaration, name, offset) in tokens::declarations(authored) {
        if declaration == "override" {
            return Err(ShaderCompileError::Interface);
        }
        // Preserve the stock sampling name across the switch to explicit POM gradients.
        let receiver = declaration == "fn" && name == Hook::ShadowReceiver.name();
        if name == "textureSample" || (!receiver && reserved.binary_search(&name).is_ok()) {
            return Err(ShaderCompileError::ReservedName {
                name: name.to_owned(),
                location: authored_location(offset),
            });
        }
    }
    if let Some((name, offset)) = tokens::specialization_identifier(authored) {
        return Err(ShaderCompileError::ReservedName {
            name: name.to_owned(),
            location: authored_location(offset),
        });
    }
    let base = options.shader_base(hooks);
    let mut count =
        SourceByteCount::new(base.len() + authored.len() + MAX_MATERIAL_3D_SOURCE_BYTES);
    write_shader(
        &mut count,
        authored,
        &base,
        layout,
        options.uses_scene_color && !options.supports_transmission(),
        hooks,
    )
    .map_err(|_| ShaderCompileError::TooLarge)?;
    let mut source = String::with_capacity(count.bytes());
    write_shader(
        &mut source,
        authored,
        &base,
        layout,
        options.uses_scene_color && !options.supports_transmission(),
        hooks,
    )
    .map_err(|_| ShaderCompileError::TooLarge)?;

    let offset = source.len() - authored.len();
    let assembled_origin = |position: usize| origin(position.checked_sub(offset)?);
    let location = |span: Span| {
        span.to_range()
            .and_then(|range| range.start.checked_sub(offset))
            .map_or_else(|| wgsl_location(&source, span), &authored_location)
    };
    let module = match wgsl::parse(&source, assembled_origin) {
        Ok(module) => module,
        Err(error) => {
            if let Some(signature_error) =
                diagnose_hook_signatures(authored, layout, options, hooks)
            {
                return Err(signature_error);
            }
            return Err(ShaderCompileError::Invalid(error));
        }
    };
    let expected = MATERIAL_ENTRY_POINTS
        .as_ref()
        .map_err(|error| ShaderCompileError::Invalid(error.clone()))?;
    if !has_exact_entry_points(&module, expected) || !module.overrides.is_empty() {
        return Err(ShaderCompileError::Interface);
    }
    let derivative_uniformity =
        FilterableTriggeringRule::Standard(StandardFilterableTriggeringRule::DerivativeUniformity);
    for (handle, filter) in module.diagnostic_filters.iter() {
        if filter.inner.triggering_rule == derivative_uniformity
            && filter.inner.new_severity != Severity::Error
        {
            return Err(ShaderCompileError::Invalid(format!(
                "material hooks require error-level derivative_uniformity at {}",
                location(module.diagnostic_filters.get_span(handle))
            )));
        }
    }
    let authored_functions = || {
        module.functions.iter().filter(|(handle, _)| {
            module
                .functions
                .get_span(*handle)
                .to_range()
                .is_some_and(|range| range.start >= offset)
        })
    };
    let mut actual_hooks = Material3dHooks::default();
    for name in authored_functions().filter_map(|(_, function)| function.name.as_deref()) {
        actual_hooks.record(name);
    }
    if hooks != actual_hooks {
        return Err(ShaderCompileError::Interface);
    }
    if hooks == Material3dHooks::default() {
        return Err(ShaderCompileError::Invalid(
            "material must define at least one of vertex_displace, surface_override, \
             shadow_coverage, shadow_receiver_offset, direct_light_custom, indirect_light_custom, or lighting_custom"
                .to_owned(),
        ));
    }
    if options.tier == MaterialLayoutTier::UnlitCustom
        && (hooks.shadow_receiver_offset
            || hooks.direct_light_custom
            || hooks.indirect_light_custom)
    {
        return Err(ShaderCompileError::Invalid(
            "shadow_receiver_offset, direct_light_custom and indirect_light_custom require a lit material tier".to_owned(),
        ));
    }
    let (bindings, parameter_layout) = bindings::reflect(&module, base.len(), options, layout)?;
    // Diagnose discard in authored vertex and fragment helpers even if stage validation would
    // fail first, or if a helper has no callers in this material.
    for (_, function) in authored_functions() {
        if let Some(span) = find_statement_span(&function.body, |statement| {
            matches!(statement, Statement::Kill)
        }) {
            return Err(ShaderCompileError::FragmentDiscard {
                location: location(span),
            });
        }
    }
    let mut checked_hooks = Vec::with_capacity(Hook::ALL.len());
    for hook in Hook::ALL.into_iter().filter(|&hook| hooks.contains(hook)) {
        let handle = hook.check_signature(&module)?;
        if hook == Hook::Vertex
            && let Some(span) = invalid_vertex_sample(&module, handle)
        {
            return Err(ShaderCompileError::VertexSampling {
                location: location(span),
            });
        }
        checked_hooks.push((hook, handle));
    }
    let info =
        wgsl::validate(&module, &source, assembled_origin).map_err(ShaderCompileError::Invalid)?;
    if let Some((handle, function)) =
        authored_functions().find(|(handle, _)| info[*handle].may_kill)
    {
        let span = find_statement_span(&function.body, |statement| {
            matches!(statement, Statement::Call { function, .. } if info[*function].may_kill)
        }).unwrap_or_else(|| module.functions.get_span(handle));
        return Err(ShaderCompileError::FragmentDiscard {
            location: location(span),
        });
    }
    let mut vertex_reads_parameters = false;
    for (hook, handle) in checked_hooks {
        hook.validate_resources(&module, &info[handle])?;
        if hook == Hook::Vertex {
            vertex_reads_parameters = module.global_variables.iter().any(|(global, var)| {
                var.binding
                    .as_ref()
                    .is_some_and(|binding| binding.group == 3 && binding.binding == 0)
                    && !info[handle][global].is_empty()
            });
        }
    }
    let mut view_resources = Material3dViewResources::default();
    for (handle, global) in module.global_variables.iter() {
        let needed = match global.binding.as_ref().map(|b| (b.group, b.binding)) {
            Some((0, CLOUD_SHADOW_BINDING)) => &mut view_resources.cloud_shadow,
            Some((1, 5 | 6)) => &mut view_resources.wind_field,
            _ => continue,
        };
        // Uncalled authored helpers still need their referenced globals to link.
        *needed |= authored_functions().any(|(function, _)| !info[function][handle].is_empty());
    }

    let (resource_layout, occupied) =
        Material3dResourceLayout::validate_abi(bindings, options, view_resources.cloud_shadow)?;
    view_resources.cloud_slot_occupied = occupied;
    let previous_parameters_binding =
        vertex_reads_parameters.then(|| resource_layout.previous_slot());
    let digest = material_digest(&source, options, hooks);
    Ok(CompiledMaterial3d {
        source,
        authored_offset: offset,
        digest,
        resource_layout,
        parameter_layout,
        generated_parameters: layout.is_some(),
        options,
        hooks,
        view_resources,
        previous_parameters_binding,
    })
}

fn wgsl_location(source: &str, span: Span) -> String {
    let location = span.location(source);
    format!(
        "WGSL line {}, column {}",
        location.line_number, location.line_position
    )
}

fn diagnose_hook_signatures(
    authored: &str,
    layout: Option<&MaterialParameterLayout>,
    options: Material3dOptions,
    hooks: Material3dHooks,
) -> Option<ShaderCompileError> {
    if hooks == Material3dHooks::default() {
        return None;
    }
    let mut renames: Vec<(usize, usize, String)> = Vec::new();
    for (declaration, name, offset) in tokens::declarations(authored) {
        if declaration == "fn" && Hook::ALL.iter().any(|hook| hook.name() == name) {
            renames.push((
                offset,
                offset + name.len(),
                format!("nara_probe_hook_{name}"),
            ));
        }
    }
    if renames.is_empty() {
        return None;
    }
    let mut renamed = String::with_capacity(authored.len() + renames.len() * 18);
    let mut cursor = 0;
    for (start, end, replacement) in renames {
        renamed.push_str(&authored[cursor..start]);
        renamed.push_str(&replacement);
        cursor = end;
    }
    renamed.push_str(&authored[cursor..]);

    let probe_hooks = Material3dHooks {
        shadow_coverage: hooks.shadow_coverage,
        ..Default::default()
    };
    let probe_base = options.shader_base(probe_hooks);
    let mut probe_source = String::with_capacity(probe_base.len() + renamed.len() + 2048);
    probe_source.push_str(&probe_base);
    if let Some(layout) = layout {
        write_parameter_uniform(&mut probe_source, layout, 3, 0).ok()?;
    }
    if options.uses_scene_color && !options.supports_transmission() {
        probe_source.push_str(SCENE_COLOR_BINDINGS);
    }
    for &(_, default) in PBR_MATERIAL_FULL_DEFAULT_HOOKS {
        probe_source.push_str(default);
        probe_source.push('\n');
    }
    if hooks.shadow_coverage
        && !PBR_MATERIAL_FULL_DEFAULT_HOOKS
            .iter()
            .any(|(name, _)| *name == Hook::ShadowCoverage.name())
    {
        probe_source.push_str(
            "fn shadow_coverage(input: ShadowCoverageInput) -> f32 { return input.base_color_alpha; }\n",
        );
    }
    probe_source.push('\n');
    probe_source.push_str(&renamed);

    let probe_module = wgsl::parse(&probe_source, |_| None).ok()?;
    for hook in Hook::ALL.into_iter().filter(|&hook| hooks.contains(hook)) {
        let probe_name = format!("nara_probe_hook_{}", hook.name());
        if let Err(err) = hook.check_signature_named(&probe_module, &probe_name) {
            return Some(err);
        }
    }
    None
}

fn write_shader(
    writer: &mut impl fmt::Write,
    authored: &str,
    base: &str,
    layout: Option<&MaterialParameterLayout>,
    scene_color: bool,
    hooks: Material3dHooks,
) -> fmt::Result {
    writer.write_str(base)?;
    if let Some(layout) = layout {
        write_parameter_uniform(writer, layout, 3, 0)?;
    }
    if scene_color {
        writer.write_str(SCENE_COLOR_BINDINGS)?;
    }
    for &(_, default) in PBR_MATERIAL_FULL_DEFAULT_HOOKS.iter().filter(|(name, _)| {
        !Hook::ALL
            .into_iter()
            .any(|hook| hooks.contains(hook) && hook.name() == *name)
    }) {
        writeln!(writer, "{default}")?;
    }
    writer.write_char('\n')?;
    writer.write_str(authored)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hook {
    Vertex,
    Surface,
    ShadowCoverage,
    ShadowReceiver,
    DirectLight,
    IndirectLight,
    Lighting,
}

impl Hook {
    const ALL: [Self; 7] = [
        Self::Vertex,
        Self::Surface,
        Self::ShadowCoverage,
        Self::ShadowReceiver,
        Self::DirectLight,
        Self::IndirectLight,
        Self::Lighting,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Vertex => "vertex_displace",
            Self::Surface => "surface_override",
            Self::ShadowCoverage => "shadow_coverage",
            Self::ShadowReceiver => "shadow_receiver_offset",
            Self::DirectLight => "direct_light_custom",
            Self::IndirectLight => "indirect_light_custom",
            Self::Lighting => "lighting_custom",
        }
    }

    fn check_signature(self, module: &Module) -> Result<Handle<Function>, ShaderCompileError> {
        self.check_signature_named(module, self.name())
    }

    fn check_signature_named(
        self,
        module: &Module,
        fn_name: &str,
    ) -> Result<Handle<Function>, ShaderCompileError> {
        let (input_name, output_name) = match self {
            Self::Vertex => ("VertexDisplaceInput", "VertexDisplacement"),
            Self::Surface => ("SurfaceOverrideInput", "SurfaceOverrideOutput"),
            Self::ShadowReceiver => ("ShadowReceiverInput", "vec3f"),
            Self::ShadowCoverage => ("ShadowCoverageInput", "f32"),
            Self::DirectLight => ("DirectLightingInput", "DirectLightingOutput"),
            Self::IndirectLight => ("IndirectLightingInput", "IndirectLightingOutput"),
            Self::Lighting => ("LightingCustomInput", "vec3f"),
        };
        if let Some((handle, function)) = module
            .functions
            .iter()
            .find(|(_, function)| function.name.as_deref() == Some(fn_name))
            && let [input] = function.arguments.as_slice()
            && input.binding.is_none()
            && module.types[input.ty].name.as_deref() == Some(input_name)
            && function.result.as_ref().is_some_and(|result| {
                result.binding.is_none()
                    && match self {
                        Self::ShadowCoverage => matches!(
                            module.types[result.ty].inner,
                            TypeInner::Scalar(Scalar::F32)
                        ),
                        Self::ShadowReceiver | Self::Lighting => matches!(
                            module.types[result.ty].inner,
                            TypeInner::Vector {
                                size: VectorSize::Tri,
                                scalar: Scalar::F32,
                            }
                        ),
                        _ => module.types[result.ty].name.as_deref() == Some(output_name),
                    }
            })
        {
            return Ok(handle);
        }
        Err(ShaderCompileError::Invalid(format!(
            "expected fn {}(input: {input_name}) -> {output_name}",
            self.name(),
        )))
    }

    fn validate_resources(
        self,
        module: &Module,
        info: &naga::valid::FunctionInfo,
    ) -> Result<(), ShaderCompileError> {
        for (handle, global) in module.global_variables.iter() {
            if let Some(binding) = &global.binding
                && !info[handle].is_empty()
                && !self.allows_binding(binding.group, binding.binding)
            {
                return Err(ShaderCompileError::HookResource {
                    hook: self.name(),
                    name: global.name.clone().unwrap_or_default(),
                    group: binding.group,
                    binding: binding.binding,
                });
            }
        }
        Ok(())
    }

    const fn allows_binding(self, group: u32, binding: u32) -> bool {
        match self {
            Self::Vertex => matches!((group, binding), (1, 0 | 1 | 4..=6) | (3, 0 | 1 | 4..)),
            Self::Surface | Self::ShadowCoverage | Self::ShadowReceiver => matches!(
                (group, binding),
                (0, 0) | (1, 0 | 3) | (2, _) | (3, 0 | 1 | 4..)
            ),
            Self::DirectLight | Self::IndirectLight | Self::Lighting => match group {
                0 => !matches!(binding, 2 | 3 | 6),
                3 => true,
                _ => Self::Surface.allows_binding(group, binding),
            },
        }
    }
}

fn invalid_vertex_sample(module: &Module, hook: Handle<Function>) -> Option<Span> {
    let mut visited = vec![false; module.functions.len()];
    let mut pending = vec![hook];
    while let Some(handle) = pending.pop() {
        if std::mem::replace(&mut visited[handle.index()], true) {
            continue;
        }
        let function = &module.functions[handle];
        for (expression, expr) in function.expressions.iter() {
            if let naga::Expression::ImageSample { level, gather, .. } = expr
                && (gather.is_some() || !matches!(level, naga::SampleLevel::Exact(_)))
            {
                return Some(function.expressions.get_span(expression));
            }
        }
        visit_statements(&function.body, &mut |statement, _| {
            if let Statement::Call { function, .. } = statement {
                pending.push(*function);
            }
        });
    }
    None
}

fn find_statement_span(block: &Block, mut matches: impl FnMut(&Statement) -> bool) -> Option<Span> {
    let mut found = None;
    visit_statements(block, &mut |statement, span| {
        if found.is_none() && matches(statement) {
            found = Some(span);
        }
    });
    found
}

pub(super) fn visit_statements(block: &Block, visit: &mut impl FnMut(&Statement, Span)) {
    let mut pending = vec![block.span_iter()];
    while let Some(statements) = pending.last_mut() {
        let Some((statement, &span)) = statements.next() else {
            pending.pop();
            continue;
        };
        visit(statement, span);
        match statement {
            Statement::Block(block) => pending.push(block.span_iter()),
            Statement::If { accept, reject, .. } => {
                pending.extend([reject.span_iter(), accept.span_iter()]);
            }
            Statement::Switch { cases, .. } => {
                pending.extend(cases.iter().rev().map(|case| case.body.span_iter()));
            }
            Statement::Loop {
                body, continuing, ..
            } => {
                pending.extend([continuing.span_iter(), body.span_iter()]);
            }
            _ => {}
        }
    }
}
