use naga::{Block, Expression, Function, Handle, ResourceBinding, Span, Statement};

use super::{CompiledMaterial3d, ShaderCompileError, visit_statements, wgsl};

impl CompiledMaterial3d {
    /// Returns the motion-only group 3 slot for an authored uniform read by displacement.
    #[doc(hidden)]
    #[must_use]
    pub const fn previous_parameters_binding(&self) -> Option<u32> {
        self.previous_parameters_binding
    }

    /// Assembles a motion replay module whose previous-pose evaluator reads a second uniform.
    /// Each evaluator has its own parameter-dependent call graph, preserving pointer types,
    /// lexical scope, and shared helpers. Only the replay entry points are emitted.
    #[doc(hidden)]
    pub fn motion_parameter_source(
        &self,
        source: &str,
        prefix: &str,
    ) -> Result<String, ShaderCompileError> {
        let invalid = |message: &str| ShaderCompileError::Invalid(message.into());
        let binding = self
            .previous_parameters_binding()
            .ok_or_else(|| invalid("material has no displacement parameter reads"))?;
        let mut module = wgsl::parse(source, |_| None).map_err(ShaderCompileError::Invalid)?;
        let info =
            wgsl::validate(&module, source, |_| None).map_err(ShaderCompileError::Invalid)?;
        let (current, uniform) = module
            .global_variables
            .iter()
            .find(|(_, var)| {
                var.binding
                    == Some(ResourceBinding {
                        group: 3,
                        binding: 0,
                    })
            })
            .ok_or_else(|| invalid("material parameter binding missing from motion module"))?;
        let mut historical = uniform.clone();
        historical.name = Some(format!("{prefix}parameters"));
        historical.binding = Some(ResourceBinding { group: 3, binding });
        let historical = module.global_variables.append(historical, Span::UNDEFINED);
        let previous_name = format!("{prefix}previous");
        let evaluator = module
            .functions
            .iter()
            .find_map(|(handle, function)| {
                (function.name.as_deref() == Some(previous_name.as_str())).then_some(handle)
            })
            .ok_or_else(|| invalid("previous-pose evaluator missing from motion module"))?;

        let mut reachable = vec![false; module.functions.len()];
        let mut pending = vec![evaluator];
        while let Some(handle) = pending.pop() {
            if info[handle][current].is_empty()
                || std::mem::replace(&mut reachable[handle.index()], true)
            {
                continue;
            }
            visit_statements(&module.functions[handle].body, &mut |statement, _| {
                if let Statement::Call { function, .. } = statement {
                    pending.push(*function);
                }
            });
        }
        let functions: Vec<_> = module.functions.iter().map(|(handle, _)| handle).collect();
        let mut copies = vec![None; reachable.len()];
        for &handle in functions.iter().filter(|handle| reachable[handle.index()]) {
            let mut copy = module.functions[handle].clone();
            copy.name = Some(format!("{prefix}history_{}", handle.index()));
            for (_, expression) in copy.expressions.iter_mut() {
                if let Expression::GlobalVariable(global) = expression
                    && *global == current
                {
                    *global = historical;
                }
            }
            redirect_calls(&mut copy, |callee| copies[callee.index()]);
            copies[handle.index()] = Some(module.functions.append(copy, Span::UNDEFINED));
        }
        let historical_evaluator = copies[evaluator.index()]
            .ok_or_else(|| invalid("motion evaluator does not read material parameters"))?;

        // Naga stores callees before their callers. Rebuild callers in that order so both
        // vertex entries can redirect the shared motion helper without changing its current pose.
        copies.fill(None);
        copies[evaluator.index()] = Some(historical_evaluator);
        for handle in functions {
            let function = &module.functions[handle];
            let mut calls_replay = false;
            visit_statements(&function.body, &mut |statement, _| {
                if let Statement::Call { function, .. } = statement {
                    calls_replay |= copies[function.index()].is_some();
                }
            });
            if calls_replay {
                let mut copy = function.clone();
                copy.name = Some(format!("{prefix}replay_{}", handle.index()));
                redirect_calls(&mut copy, |callee| copies[callee.index()]);
                copies[handle.index()] = Some(module.functions.append(copy, Span::UNDEFINED));
            }
        }
        module
            .entry_points
            .retain(|entry| entry.name.starts_with(prefix));
        for entry in &mut module.entry_points {
            if entry.stage == naga::ShaderStage::Vertex {
                redirect_calls(&mut entry.function, |callee| copies[callee.index()]);
            }
        }

        naga::compact::compact(&mut module, naga::compact::KeepUnused::No);
        let info =
            wgsl::validate(&module, source, |_| None).map_err(ShaderCompileError::Invalid)?;
        let mut wgsl =
            naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
                .map_err(|error| ShaderCompileError::Invalid(error.to_string()))?;
        // Naga appends an underscore to identifiers ending in digits. Restore the
        // reserved pipeline key after compacting combined color and motion stages.
        if wgsl.contains("override nara_spec_tier2_") {
            const TIER2: &str = "nara_spec_tier2_";
            let word = |c: char| c == '_' || c.is_alphanumeric();
            let mut start = 0;
            while let Some(offset) = wgsl[start..].find(TIER2) {
                let pos = start + offset;
                start = pos + TIER2.len();
                if !wgsl[..pos].ends_with(word) && !wgsl[start..].starts_with(word) {
                    start -= 1;
                    wgsl.remove(start);
                }
            }
        }
        // Naga rounds the largest finite f32 up in decimal. Tint checks the exact
        // literal before rounding. A leading minus is a separate WGSL token.
        const ROUNDED_MAX: &str = "340282350000000000000000000000000000000f";
        Ok(if wgsl.contains(ROUNDED_MAX) {
            wgsl.replace(ROUNDED_MAX, "0x1.fffffep+127f")
        } else {
            wgsl
        })
    }
}

fn redirect_calls(
    function: &mut Function,
    replacement: impl Fn(Handle<Function>) -> Option<Handle<Function>>,
) {
    fn redirect_block(
        block: &mut Block,
        replacement: &impl Fn(Handle<Function>) -> Option<Handle<Function>>,
    ) {
        for statement in block.iter_mut() {
            match statement {
                Statement::Call { function, .. } => {
                    *function = replacement(*function).unwrap_or(*function)
                }
                Statement::Block(block) => redirect_block(block, replacement),
                Statement::If { accept, reject, .. } => {
                    redirect_block(accept, replacement);
                    redirect_block(reject, replacement);
                }
                Statement::Switch { cases, .. } => {
                    for case in cases {
                        redirect_block(&mut case.body, replacement);
                    }
                }
                Statement::Loop {
                    body, continuing, ..
                } => {
                    redirect_block(body, replacement);
                    redirect_block(continuing, replacement);
                }
                _ => {}
            }
        }
    }
    redirect_block(&mut function.body, &replacement);
    for (_, expression) in function.expressions.iter_mut() {
        if let Expression::CallResult(callee) = expression {
            *callee = replacement(*callee).unwrap_or(*callee);
        }
    }
}
