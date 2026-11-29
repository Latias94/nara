use std::fmt;
use std::sync::LazyLock;

use naga::{AddressSpace, Module, ShaderStage};
use nara_render_core::material::shader::{
    SourceByteCount, has_exact_entry_points, parameter_kind, parse_wgsl,
    validate_parameter_uniform, validate_wgsl, write_parameter_uniform,
};
use nara_render_core::material::{MaterialParameterKind, MaterialParameterLayout};

use super::{
    MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING, Material3dShaderError, PBR, STOCK_SHADER,
};

const MAX_SOURCE_BYTES: usize = 64 * 1024;
type EntryPoints = Vec<(String, ShaderStage)>;
static STOCK_ENTRY_POINTS: LazyLock<Result<EntryPoints, String>> = LazyLock::new(|| {
    Ok(parse_wgsl(STOCK_SHADER)?
        .entry_points
        .into_iter()
        .map(|entry| (entry.name, entry.stage))
        .collect())
});

pub(super) fn compile(
    source: &str,
    layout: Option<&MaterialParameterLayout>,
) -> Result<String, Material3dShaderError> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Material3dShaderError::TooLarge);
    }
    let mut counter = SourceByteCount::new(PBR.len() + source.len() + 1 + MAX_SOURCE_BYTES);
    write_shader(&mut counter, source, layout).map_err(|_| Material3dShaderError::TooLarge)?;
    let mut assembled = String::with_capacity(counter.bytes());
    write_shader(&mut assembled, source, layout).map_err(|_| Material3dShaderError::TooLarge)?;

    let module = parse_wgsl(&assembled).map_err(Material3dShaderError::Invalid)?;
    let stock_entry_points = STOCK_ENTRY_POINTS
        .as_ref()
        .map_err(|error| Material3dShaderError::Invalid(error.clone()))?;
    if !has_exact_entry_points(&module, stock_entry_points) || !module.overrides.is_empty() {
        return Err(Material3dShaderError::Interface);
    }
    validate_bindings(&module, layout)?;
    let hook = material_hook(&module)?;
    let info = validate_wgsl(&module, &assembled).map_err(Material3dShaderError::Invalid)?;
    let hook_info = &info[hook];
    if hook_info.may_kill {
        return Err(Material3dShaderError::FragmentDiscard);
    }
    // The skin palette, instance lookup, and shadow-pass camera are vertex-only.
    for (handle, global) in module.global_variables.iter() {
        if matches!(
            global.name.as_deref(),
            Some("joints" | "instance_draws" | "shadow_camera")
        ) && !hook_info[handle].is_empty()
        {
            return Err(Material3dShaderError::Interface);
        }
    }
    Ok(assembled)
}

fn write_shader(
    writer: &mut impl fmt::Write,
    source: &str,
    layout: Option<&MaterialParameterLayout>,
) -> fmt::Result {
    writer.write_str(PBR)?;
    if let Some(layout) = layout {
        write_parameter_uniform(
            writer,
            layout,
            MATERIAL_BIND_GROUP,
            MATERIAL_UNIFORM_BINDING,
        )?;
    }
    writer.write_char('\n')?;
    writer.write_str(source)
}

fn validate_bindings(
    module: &Module,
    mut expected_uniform: Option<&MaterialParameterLayout>,
) -> Result<(), Material3dShaderError> {
    for (handle, variable) in module.global_variables.iter() {
        if module
            .global_variables
            .get_span(handle)
            .to_range()
            .is_some_and(|range| range.end <= PBR.len())
            || (variable.binding.is_none() && variable.space == AddressSpace::Private)
        {
            continue;
        }
        if let Some(layout) = expected_uniform.take()
            && variable.name.as_deref() == Some("material_parameters")
            && variable.space == AddressSpace::Uniform
            && variable.binding.as_ref().is_some_and(|binding| {
                binding.group == MATERIAL_BIND_GROUP && binding.binding == MATERIAL_UNIFORM_BINDING
            })
        {
            validate_parameter_uniform(layout, module, variable.ty)
                .map_err(Material3dShaderError::Invalid)?;
        } else {
            return Err(Material3dShaderError::Interface);
        }
    }
    if expected_uniform.is_some() {
        return Err(Material3dShaderError::Interface);
    }
    Ok(())
}

fn material_hook(module: &Module) -> Result<naga::Handle<naga::Function>, Material3dShaderError> {
    if let Some((handle, function)) = module
        .functions
        .iter()
        .find(|(_, function)| function.name.as_deref() == Some("material_color"))
        && let [input] = function.arguments.as_slice()
        && input.binding.is_none()
        && module.types[input.ty].name.as_deref() == Some("MaterialInput")
        && function.result.as_ref().is_some_and(|result| {
            result.binding.is_none()
                && parameter_kind(&module.types[result.ty].inner)
                    == Some(MaterialParameterKind::Vec3)
        })
    {
        return Ok(handle);
    }
    Err(Material3dShaderError::Invalid(
        "expected fn material_color(input: MaterialInput) -> vec3f".to_owned(),
    ))
}
