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
        let to_clone: Vec<_> = module
            .functions
            .iter()
            .map(|(handle, _)| handle)
            .filter(|handle| reachable[handle.index()])
            .collect();
        let mut copies = vec![None; reachable.len()];
        for handle in to_clone {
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
        module
            .entry_points
            .retain(|entry| entry.name.starts_with(prefix));
        let vertex_name = format!("{prefix}vs");
        let vertex = module
            .entry_points
            .iter_mut()
            .find(|entry| entry.name == vertex_name)
            .ok_or_else(|| invalid("motion vertex entry point missing"))?;
        redirect_calls(&mut vertex.function, |callee| {
            (callee == evaluator).then_some(historical_evaluator)
        });

        naga::compact::compact(&mut module, naga::compact::KeepUnused::No);
        let info =
            wgsl::validate(&module, source, |_| None).map_err(ShaderCompileError::Invalid)?;
        naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
            .map_err(|error| ShaderCompileError::Invalid(error.to_string()))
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
