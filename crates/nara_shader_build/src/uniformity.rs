//! Fragment and compute control-flow checks for operations that require uniform execution.

mod frame;

use std::{collections::HashMap, error::Error, fmt};

use naga::{
    AddressSpace, Binding, BuiltIn, Function, Handle, Module, ShaderStage, Span, StorageAccess,
    TypeInner,
    diagnostic_filter::{FilterableTriggeringRule, Severity, StandardFilterableTriggeringRule},
    valid::ModuleInfo,
};

/// A shader violated a uniformity requirement or exceeded the analysis limits.
#[derive(Debug)]
pub struct UniformityError {
    span: Span,
    kind: ErrorKind,
}

#[derive(Debug)]
enum ErrorKind {
    ControlFlow {
        scope: &'static str,
        operation: &'static str,
        remedy: &'static str,
    },
    Operand {
        operation: &'static str,
        operand: &'static str,
    },
    AnalysisLimit,
}

impl UniformityError {
    /// The operation's span in the WGSL supplied to Naga.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    const fn analysis_limit(span: Span) -> Self {
        Self {
            span,
            kind: ErrorKind::AnalysisLimit,
        }
    }
}

impl fmt::Display for UniformityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            ErrorKind::ControlFlow {
                scope,
                operation,
                remedy,
            } => {
                write!(
                    f,
                    "{operation} requires uniform {scope} control flow. {remedy}"
                )
            }
            ErrorKind::Operand { operation, operand } => {
                write!(f, "{operation} requires a uniform {operand} argument.")
            }
            ErrorKind::AnalysisLimit => f.write_str("shader uniformity analysis limit exceeded"),
        }
    }
}

impl Error for UniformityError {}

// Share a work budget across entry points and helpers, including cached call lookups and
// loop reanalysis. Bound the native stack separately across nested blocks and calls.
const MAX_ANALYSIS_WORK: usize = 262_144;
const MAX_ANALYSIS_DEPTH: usize = 128;

/// Checks fragment and compute entry points and all helpers using Naga's analysis of this module.
///
/// Uncalled helpers start with uniform arguments so they can be checked for violations
/// independent of their callers. Called helpers use the incoming control and value facts.
pub fn validate(module: &Module, info: &ModuleInfo) -> Result<(), UniformityError> {
    let mut analyzer = Analyzer {
        module,
        info,
        derivative_errors: derivative_filters(module),
        analyzed: vec![false; module.functions.len()],
        calls: HashMap::new(),
        work_remaining: MAX_ANALYSIS_WORK,
        depth: 0,
    };
    for (index, entry) in module.entry_points.iter().enumerate() {
        if matches!(entry.stage, ShaderStage::Fragment | ShaderStage::Compute) {
            let arguments = entry
                .function
                .arguments
                .iter()
                .map(|argument| {
                    let compute = entry.stage == ShaderStage::Compute;
                    let (uniform, input) = match &module.types[argument.ty].inner {
                        TypeInner::Struct { members, .. } if compute => (
                            members
                                .iter()
                                .all(|member| is_workgroup_input(member.binding.as_ref())),
                            Some(argument.ty),
                        ),
                        _ => (
                            compute && is_workgroup_input(argument.binding.as_ref()),
                            None,
                        ),
                    };
                    Argument {
                        value: Uniformity::from_control(uniform),
                        pointee: None,
                        input,
                    }
                })
                .collect::<Vec<_>>();
            analyzer.run(
                &entry.function,
                info.get_entry_point(index),
                &arguments,
                Vec::new(),
                true,
                entry
                    .function
                    .body
                    .span_iter()
                    .find_map(|(_, &span)| span.is_defined().then_some(span))
                    .unwrap_or_default(),
            )?;
        }
    }
    for (handle, function) in module.functions.iter() {
        if !analyzer.analyzed[handle.index()] {
            let mut variables = Vec::new();
            let arguments = function
                .arguments
                .iter()
                .map(|parameter| {
                    let pointee = module.types[parameter.ty]
                        .inner
                        .pointer_space()
                        .map(|space| {
                            if space == AddressSpace::Function {
                                let slot = variables.len();
                                variables.push(Uniformity::Uniform);
                                Pointee::Variable { slot, whole: true }
                            } else {
                                Pointee::Untracked(global_memory_uniformity(space))
                            }
                        });
                    Argument {
                        value: Uniformity::Uniform,
                        pointee,
                        input: None,
                    }
                })
                .collect();
            analyzer.call(
                CallContext {
                    function: handle,
                    uniform: true,
                    arguments,
                    variables,
                },
                module.functions.get_span(handle),
            )?;
        }
    }
    Ok(())
}

fn is_workgroup_input(binding: Option<&Binding>) -> bool {
    matches!(
        binding,
        Some(Binding::BuiltIn(
            BuiltIn::WorkGroupId | BuiltIn::NumWorkGroups
        ))
    )
}

fn derivative_filters(module: &Module) -> Vec<bool> {
    use FilterableTriggeringRule::Standard;
    use StandardFilterableTriggeringRule::DerivativeUniformity;

    // Naga records module and function filters in parent-before-child order. It rejects
    // diagnostic attributes on statements during WGSL parsing in this version.
    let mut errors = Vec::with_capacity(module.diagnostic_filters.len());
    for (_, node) in module.diagnostic_filters.iter() {
        errors.push(
            if node.inner.triggering_rule == Standard(DerivativeUniformity) {
                node.inner.new_severity == Severity::Error
            } else {
                node.parent.is_none_or(|parent| errors[parent.index()])
            },
        );
    }
    errors
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
enum Uniformity {
    #[default]
    Uniform,
    NonUniform,
}

impl Uniformity {
    fn join(self, other: Self) -> Self {
        if other == Self::NonUniform {
            other
        } else {
            self
        }
    }

    fn from_control(uniform: bool) -> Self {
        if uniform {
            Self::Uniform
        } else {
            Self::NonUniform
        }
    }
}

struct State {
    variables: Vec<Uniformity>,
    uniform: bool,
}

impl State {
    fn fork(&self, analyzer: &mut Analyzer<'_>, span: Span) -> Result<Self, UniformityError> {
        analyzer.spend(self.variables.len(), span)?;
        Ok(Self {
            variables: self.variables.clone(),
            uniform: self.uniform,
        })
    }

    fn join(
        &mut self,
        other: &Self,
        analyzer: &mut Analyzer<'_>,
        span: Span,
    ) -> Result<bool, UniformityError> {
        analyzer.spend(self.variables.len(), span)?;
        let mut changed = self.uniform && !other.uniform;
        self.uniform &= other.uniform;
        for (value, &incoming) in self.variables.iter_mut().zip(&other.variables) {
            let joined = value.join(incoming);
            changed |= *value != joined;
            *value = joined;
        }
        Ok(changed)
    }
}

fn join_paths(
    target: &mut Option<State>,
    incoming: Option<State>,
    analyzer: &mut Analyzer<'_>,
    span: Span,
) -> Result<(), UniformityError> {
    if let Some(incoming) = incoming {
        if let Some(target) = target {
            target.join(&incoming, analyzer, span)?;
        } else {
            *target = Some(incoming);
        }
    }
    Ok(())
}

#[derive(Default)]
struct Flow {
    next: Option<State>,
    broken: Option<State>,
    continued: Option<State>,
    returned: Option<State>,
    return_value: Uniformity,
}

impl Flow {
    fn next(state: State) -> Self {
        Self {
            next: Some(state),
            ..Self::default()
        }
    }

    fn join(
        &mut self,
        other: Self,
        analyzer: &mut Analyzer<'_>,
        span: Span,
    ) -> Result<(), UniformityError> {
        join_paths(&mut self.next, other.next, analyzer, span)?;
        join_paths(&mut self.broken, other.broken, analyzer, span)?;
        join_paths(&mut self.continued, other.continued, analyzer, span)?;
        join_paths(&mut self.returned, other.returned, analyzer, span)?;
        self.return_value = self.return_value.join(other.return_value);
        Ok(())
    }

    fn divergent_exit(&self) -> bool {
        [&self.broken, &self.continued, &self.returned]
            .into_iter()
            .flatten()
            .any(|state| !state.uniform)
    }

    fn rejoin(&mut self, parent_uniform: bool) {
        let divergent_exit = self.divergent_exit();
        if let Some(next) = &mut self.next {
            next.uniform = parent_uniform && !divergent_exit;
        }
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Pointee {
    Variable { slot: usize, whole: bool },
    Untracked(Uniformity),
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Argument {
    value: Uniformity,
    pointee: Option<Pointee>,
    /// Entry-point struct whose individual builtin bindings are known.
    input: Option<Handle<naga::Type>>,
}

#[derive(Eq, Hash, PartialEq)]
struct CallContext {
    function: Handle<Function>,
    uniform: bool,
    arguments: Vec<Argument>,
    /// Incoming facts for borrowed function-local slots. `arguments` records aliases.
    variables: Vec<Uniformity>,
}

#[derive(Clone)]
struct CallSummary {
    /// Variable facts on paths that return to the caller.
    returned: Option<Vec<Uniformity>>,
    return_value: Uniformity,
}

struct Analyzer<'a> {
    module: &'a Module,
    info: &'a ModuleInfo,
    derivative_errors: Vec<bool>,
    analyzed: Vec<bool>,
    calls: HashMap<CallContext, CallSummary>,
    work_remaining: usize,
    depth: usize,
}

impl<'a> Analyzer<'a> {
    fn spend(&mut self, work: usize, span: Span) -> Result<(), UniformityError> {
        self.work_remaining = self
            .work_remaining
            .checked_sub(work)
            .ok_or_else(|| UniformityError::analysis_limit(span))?;
        Ok(())
    }

    fn call(&mut self, context: CallContext, span: Span) -> Result<CallSummary, UniformityError> {
        let lookup_work = 1 + context.arguments.len() + context.variables.len();
        self.spend(lookup_work, span)?;
        if let Some(summary) = self.calls.get(&context).cloned() {
            self.spend(summary.returned.as_ref().map_or(0, Vec::len), span)?;
            return Ok(summary);
        }
        self.spend(context.variables.len(), span)?;
        let module = self.module;
        let handle = context.function;
        self.analyzed[handle.index()] = true;
        let summary = self.run(
            &module.functions[handle],
            &self.info[handle],
            &context.arguments,
            context.variables.clone(),
            context.uniform,
            module.functions.get_span(handle),
        )?;
        self.spend(
            lookup_work + summary.returned.as_ref().map_or(0, Vec::len),
            span,
        )?;
        self.calls.insert(context, summary.clone());
        Ok(summary)
    }
}

fn global_memory_uniformity(space: AddressSpace) -> Uniformity {
    Uniformity::from_control(match space {
        AddressSpace::Uniform | AddressSpace::Immediate => true,
        AddressSpace::Storage { access } => access == StorageAccess::LOAD,
        _ => false,
    })
}

#[cfg(test)]
#[path = "uniformity/tests.rs"]
mod tests;
