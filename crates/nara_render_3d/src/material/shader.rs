use std::fmt;
use std::sync::LazyLock;

use naga::{AddressSpace, Module, ShaderStage, valid::ModuleInfo};
use nara_render_core::material::shader::{
    SourceByteCount, has_exact_entry_points, parameter_kind, parse_wgsl,
    validate_parameter_uniform, validate_wgsl, write_parameter_uniform,
};
use nara_render_core::material::{MaterialParameterKind, MaterialParameterLayout};
use nara_render_core::shader::builtin::{PBR, PBR_MATERIAL};
#[cfg(feature = "shader-wesl")]
use nara_render_core::shader::{WeslSource, lower_wesl};

use super::{MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING, Material3dShaderError};

const MAX_SOURCE_BYTES: usize = 64 * 1024;
type EntryPoints = Vec<(String, ShaderStage)>;
static STOCK_ENTRY_POINTS: LazyLock<Result<EntryPoints, String>> = LazyLock::new(|| {
    Ok(parse_wgsl(PBR)?
        .entry_points
        .into_iter()
        .filter(|entry| {
            !matches!(
                entry.name.as_str(),
                "fs_depth_mask"
                    | "fs_wireframe"
                    | "fs_outline"
                    | "fs_outline_mask"
                    | "fs_outline_blend"
            )
        })
        .map(|entry| (entry.name, entry.stage))
        .collect())
});

pub(super) fn compile(
    source: &str,
    layout: Option<&MaterialParameterLayout>,
) -> Result<String, Material3dShaderError> {
    compile_hook(
        source,
        layout,
        |assembled, _| parse_wgsl(assembled),
        |module, assembled, _| validate_wgsl(module, assembled),
    )
}

#[cfg(feature = "shader-wesl")]
pub(super) fn compile_wesl(
    source: WeslSource<'_>,
    layout: Option<&MaterialParameterLayout>,
    read_import: impl FnMut(&str, usize) -> Result<String, String>,
) -> Result<String, Material3dShaderError> {
    let lowered = lower_wesl(source, read_import)
        .map_err(|error| Material3dShaderError::Invalid(error.to_string()))?;
    if lowered.has_module_directives() {
        return Err(Material3dShaderError::Invalid(
            "material hooks cannot add module-wide shader directives".to_owned(),
        ));
    }
    compile_hook(
        lowered.wgsl(),
        layout,
        |assembled, hook_offset| lowered.parse_assembled(assembled, hook_offset),
        |module, assembled, hook_offset| lowered.validate_assembled(module, assembled, hook_offset),
    )
}

fn compile_hook(
    source: &str,
    layout: Option<&MaterialParameterLayout>,
    parse: impl FnOnce(&str, usize) -> Result<Module, String>,
    validate: impl FnOnce(&Module, &str, usize) -> Result<ModuleInfo, String>,
) -> Result<String, Material3dShaderError> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Material3dShaderError::TooLarge);
    }
    let mut counter =
        SourceByteCount::new(PBR_MATERIAL.len() + source.len() + 1 + MAX_SOURCE_BYTES);
    write_shader(&mut counter, source, layout).map_err(|_| Material3dShaderError::TooLarge)?;
    let mut assembled = String::with_capacity(counter.bytes());
    write_shader(&mut assembled, source, layout).map_err(|_| Material3dShaderError::TooLarge)?;

    let hook_offset = assembled.len() - source.len();
    let module = parse(&assembled, hook_offset).map_err(Material3dShaderError::Invalid)?;
    let stock_entry_points = STOCK_ENTRY_POINTS
        .as_ref()
        .map_err(|error| Material3dShaderError::Invalid(error.clone()))?;
    if !has_exact_entry_points(&module, stock_entry_points) || !module.overrides.is_empty() {
        return Err(Material3dShaderError::Interface);
    }
    validate_bindings(&module, layout)?;
    let hook = material_hook(&module)?;
    let info =
        validate(&module, &assembled, hook_offset).map_err(Material3dShaderError::Invalid)?;
    let hook_info = &info[hook];
    if hook_info.may_kill {
        return Err(Material3dShaderError::FragmentDiscard);
    }
    // These bindings belong to other stages or the separate sky pipeline.
    for (handle, global) in module.global_variables.iter() {
        if matches!(
            global.name.as_deref(),
            Some(
                "joints"
                    | "instance_draws"
                    | "morph_words"
                    | "shadow_camera"
                    | "sky_image"
                    | "sky_sampler"
            )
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
    writer.write_str(PBR_MATERIAL)?;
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
            .is_some_and(|range| range.end <= PBR_MATERIAL.len())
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
